//! Filesystem-backed transcript store operations.
//!
//! Store methods validate conversation ids, enforce private storage
//! permissions, and use append-only TSV records for inspectable persistence.
//! Content edits and compaction publication share the conversation write lock:
//! once an epoch represents a prefix or selective range, its raw source cannot
//! change independently of that authoritative replay projection.

mod budget;
pub use budget::BudgetBindingLease;
mod frozen_copy;
pub use frozen_copy::SubagentForkTargetLease;
#[cfg(any(test, feature = "test-support"))]
mod legacy_fixtures;
mod presentation_append;
use presentation_append::head::Head as PresentationHead;
pub(crate) use presentation_append::head::restore_presentation_generation;
mod presentation_retention;
pub(crate) mod raw_frontier;
pub use presentation_retention::PresentationRetentionClaim;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self as std_fs, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicU8;

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, TranscriptStoreError, TranscriptStoreErrorKind};
use mez_agent::transcript::{bound_session_title, is_display_format_character};

#[cfg(test)]
type BeforePresentationCompaction = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_PRESENTATION_COMPACTION: std::cell::RefCell<Option<BeforePresentationCompaction>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_PRESENTATION_TAIL_RETIREMENT: std::cell::RefCell<Option<BeforePresentationCompaction>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static REVALIDATION_ROW_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Open raw source retained from reconciliation through receipt retirement.
/// The caller must hold the same conversation lease for the entire operation.
pub(super) struct ReconciledRawTranscript {
    path: PathBuf,
    file: std_fs::File,
    appended_image: Option<(u64, [u8; 32])>,
    cut: Option<raw_frontier::Cut>,
}

/// A checked admission image for an entirely new suffix under the same lease.
/// The selected writer must still recheck the original bytes before extension.
pub(super) struct ValidatedRawExtension {
    source: ReconciledRawTranscript,
    committed: u64,
    digest: Sha256,
    pub(crate) present: u64,
}

/// Placement observed on the original append descriptor immediately before writing.
/// This is not proof of durability, file identity across reopen, or retry safety.
/// Compaction may have moved the bytes by the time a failure is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationAppendPlacement {
    /// Device number of the original descriptor.
    pub device: u64,
    /// Inode number of the original descriptor.
    pub inode: u64,
    /// Observed tail length before the first write attempt.
    pub tail_offset: u64,
    /// Length of the complete encoded batch, including row delimiters.
    pub encoded_bytes: usize,
    /// SHA-256 of the complete encoded batch, not the bytes known to have landed.
    pub encoded_sha256: [u8; 32],
}

/// In-process evidence that an assigned ordinary batch reached tail sync but
/// failed during index publication, before compaction or catalog publication.
/// Not a durable acknowledgment, and not authority to append the rows again.
#[derive(Clone)]
pub struct PendingPresentationIndex(Arc<PendingPresentationIndexInner>);

struct PendingPresentationIndexInner {
    path: PathBuf,
    assigned: std::ops::RangeInclusive<u64>,
    placement: PresentationAppendPlacement,
    prefix_digest: [u8; 32],
    // Keep the original inode alive, even after unlink. A later conversation
    // at the same path cannot acquire its identity while the evidence exists.
    tail: std_fs::File,
}

/// Cleartext input observed during sequence allocation, before any row write.
struct PresentationPrefixObservation {
    sequence: u64,
    digest: [u8; 32],
    length: u64,
    tail: Option<std_fs::File>,
}

impl PartialEq for PendingPresentationIndex {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PendingPresentationIndex {}

impl std::fmt::Debug for PendingPresentationIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingPresentationIndex")
            .finish_non_exhaustive()
    }
}

pub use presentation_append::{
    PendingRecordedPresentation, PresentationAttempt, UnpublishedPresentation,
};

/// Original writer evidence for settling one failed presentation batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresentationRecoveryEvidence {
    /// The original tail was synced and only metadata settlement is authorized.
    Index(PendingPresentationIndex),
    /// The original pending record and exact retained rows qualify suffix repair.
    Recorded(PendingRecordedPresentation),
    /// The original writer stopped before publishing any record or rows.
    Unpublished(UnpublishedPresentation),
}

impl PresentationRecoveryEvidence {
    /// Settles only the original batch; absence or refusal never acknowledges it.
    pub fn settle(
        &self,
        store: &AgentTranscriptStore,
        entries: &[AgentPresentationEntry],
    ) -> Result<bool> {
        match self {
            Self::Index(pending) => store.settle_presentation_index(pending, entries),
            Self::Recorded(pending) => store.settle_recorded_presentation(pending, entries),
            Self::Unpublished(original) => original.settle(store, entries),
        }
    }
}

/// Failure to append one presentation batch, relative to its first row write.
#[derive(Debug, thiserror::Error)]
pub enum PresentationAppendFailure {
    /// This invocation never attempted to write the batch's rows. This does not
    /// prove that a previous attempt was unissued or that retry is appropriate.
    #[error("presentation batch not issued: {0}")]
    NotIssued(#[source] TranscriptStoreError),
    #[error("presentation batch not published: {0}")]
    Unpublished(#[source] TranscriptStoreError, UnpublishedPresentation),
    /// Some or all bytes may be present. The range is evidence of assignment,
    /// not of commit or authority to retry.
    #[error("presentation batch outcome uncertain: {error}")]
    Uncertain {
        /// Inclusive range assigned to the encoded rows, absent if the worker
        /// was lost without reporting its assignment.
        assigned: Option<std::ops::RangeInclusive<u64>>,
        /// Original tail and batch image observation, absent on worker loss.
        placement: Option<Box<PresentationAppendPlacement>>,
        /// Evidence for metadata-only settlement, absent at other failure stages.
        pending_index: Option<PendingPresentationIndex>,
        /// Original recorded writer custody, when publication succeeded.
        pending_record: Option<PendingRecordedPresentation>,
        #[source]
        error: TranscriptStoreError,
    },
}

impl PresentationAppendFailure {
    /// Returns original index-stage evidence, not inferred from the error text.
    pub fn pending_index_publication(&self) -> Option<&PendingPresentationIndex> {
        match self {
            Self::NotIssued(_) | Self::Unpublished(..) => None,
            Self::Uncertain { pending_index, .. } => pending_index.as_ref(),
        }
    }

    /// Returns the original recorded writer's evidence, not a durability receipt.
    pub fn pending_recorded_append(&self) -> Option<&PendingRecordedPresentation> {
        match self {
            Self::NotIssued(_) | Self::Unpublished(..) => None,
            Self::Uncertain { pending_record, .. } => pending_record.as_ref(),
        }
    }

    /// Captures the original writer's evidence, if the failed batch has any.
    pub fn recovery_evidence(&self) -> Option<PresentationRecoveryEvidence> {
        if let Self::Unpublished(_, original) = self {
            return Some(PresentationRecoveryEvidence::Unpublished(original.clone()));
        }
        self.pending_recorded_append()
            .cloned()
            .map(PresentationRecoveryEvidence::Recorded)
            .or_else(|| {
                self.pending_index_publication()
                    .cloned()
                    .map(PresentationRecoveryEvidence::Index)
            })
    }

    /// Preserves the original diagnostic for callers that do not recover writes.
    pub fn into_error(self) -> TranscriptStoreError {
        match self {
            Self::NotIssued(error)
            | Self::Unpublished(error, _)
            | Self::Uncertain { error, .. } => error,
        }
    }
}

impl From<TranscriptStoreError> for PresentationAppendFailure {
    fn from(error: TranscriptStoreError) -> Self {
        Self::NotIssued(error)
    }
}

use super::CompareAndSwapTranscriptEntryResult;
use super::archive::{
    ArchiveRecoveryOperation, archived_catalog_candidate, archived_catalog_candidates,
    archived_payloads_exist,
};
use super::catalog::{self, CatalogCandidate, CatalogPayloadLayout};
use super::encoding::{decode_archive_transcript_entry, encode_transcript_entry};
use super::types::{
    AgentCompactionEpoch, AgentCompactionRange, AgentPresentationEntry, AgentTranscriptStore,
    NamedAgentSession, SavedSessionCatalogStatus, SessionObjectiveMirror,
    SessionObjectiveMirrorHandleState, SessionObjectiveMirrorStatus,
    SessionObjectiveMirrorWriteRead, SessionTitleGenerationProbe, SessionTitleMirror,
    SessionTitleMirrorHandleState, SessionTitleMirrorStatus, SessionTitleMirrorWriteRead,
};
use crate::history;
use crate::permissions::{set_private_dir_permissions, set_private_file_permissions};
use crate::{
    SavedAgentSession, SavedSessionPage, SavedSessionQuery, SavedSessionRetentionFailure,
    SavedSessionRetentionPolicy, SavedSessionRetentionReport,
};
use mez_agent::transcript::{
    AgentSessionMetadata, ConversationSummary, ConversationSummaryAccumulator, TranscriptEntry,
    bounded_summary_text, summarize_conversation, transcript_entry_user_content,
    validate_conversation_id,
};
use mez_agent::{AgentConversationKind, AllowedActionSet};
use mez_mux::readline::ReadlineHistoryEntry;

/// Consumes one test-injected failure countdown and returns its previous value.
/// Zero stays exhausted; concurrent callers consume distinct countdown values.
/// CAS retains Rust 1.91 support without the deprecated `fetch_update` API.
#[cfg(any(test, feature = "test-support"))]
fn consume_failure_countdown(counter: &AtomicU8) -> u8 {
    let mut remaining = counter.load(Ordering::SeqCst);
    while let Some(next) = remaining.checked_sub(1) {
        match counter.compare_exchange_weak(remaining, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(previous) => return previous,
            Err(current) => remaining = current,
        }
    }
    0
}

/// Captured logical transcript with a separate committed prefix for publication.
/// Queued and worker-owned entries may be replayed but never prove durability.
#[derive(Debug, Clone)]
pub struct ConversationTranscriptView {
    pub committed: Vec<TranscriptEntry>,
    pub logical: Vec<TranscriptEntry>,
}

/// Ownership of one newly published fork generation, not merely its reusable id.
/// Keeping the directory open prevents inode reuse after a cooperating delete.
/// It grants only conditional compensation, never execution or access authority.
#[derive(Debug, Clone)]
pub struct ForkPublication {
    /// Complete archival summary returned by the validated fork transaction.
    pub summary: ConversationSummary,
    /// Open directory whose device/inode identify this exact created generation.
    directory: Arc<std_fs::File>,
    /// Target mutation lease retained across actor adoption; source ownership is
    /// released as soon as its coherent snapshot has been copied.
    lease: Arc<Mutex<Option<std_fs::File>>>,
}

impl ForkPublication {
    /// Ends the worker's exclusive adoption/compensation boundary. Directory
    /// identity remains available for later conditional compensation checks.
    pub fn release_adoption_lease(&self) -> Result<()> {
        self.lease
            .lock()
            .map_err(|_| TranscriptStoreError::invalid_state("fork lease poisoned"))?
            .take();
        Ok(())
    }
}

/// Bounded read shape for a captured conversation history snapshot.
#[derive(Debug, Clone, Copy)]
pub enum ConversationTranscriptRead<'a> {
    All,
    /// Validated rows owned by one turn plus global catalog snapshots.
    ForTurn(&'a str),
    /// Turn rows plus exact inherited occurrences and their lifecycle controls.
    ForTurnAndOccurrences(&'a str, &'a BTreeSet<mez_agent::ContextBlockOccurrenceId>),
    /// Validated committed rows through an actor-captured fork boundary.
    Through(u64),
    Latest(usize),
    After(u64),
}

/// Defines the SESSION TRANSCRIPT FILE NAME const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const SESSION_TRANSCRIPT_FILE_NAME: &str = "history.tsv";
/// Defines the bounded conversation summary sidecar file name for this subsystem.
///
/// The file stores one JSON object with list/resume metadata so saved-session
/// pickers do not need to decode full transcript histories.
const SESSION_SUMMARY_FILE_NAME: &str = "summary.json";
/// Defines the versioned durable conversation classification sidecar.
const SESSION_METADATA_FILE_NAME: &str = "metadata.json";
/// Current per-conversation metadata schema version.
const SESSION_METADATA_VERSION: u64 = 6;
/// Versioned authoritative summary and replay-boundary sidecar.
const COMPACTION_EPOCH_FILE_NAME: &str = "compaction-epoch.json";
/// Maximum encoded size accepted for one durable compaction epoch.
pub const COMPACTION_EPOCH_MAX_BYTES: u64 = 1024 * 1024;
/// V3 keeps the existing summary bounds while allowing structural record
/// overhead for any previously bounded legacy epoch during one-time import.
pub const ACCOUNTED_COMPACTION_EPOCH_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Checks the ordering and bounds of selective replay ranges before publication or use.
pub(super) fn validate_compaction_ranges(
    ranges: &[AgentCompactionRange],
    prefix_boundary: u64,
    next_sequence: u64,
) -> Result<()> {
    let mut previous_end = prefix_boundary;
    for range in ranges {
        if range.first_sequence <= previous_end
            || range.through_sequence < range.first_sequence
            || range.through_sequence >= next_sequence
            || range.summary.trim().is_empty()
            || range.summary.len() as u64 > COMPACTION_EPOCH_MAX_BYTES
        {
            return Err(TranscriptStoreError::invalid_args(
                "compaction epoch contains an invalid or overlapping selective range",
            ));
        }
        previous_end = range.through_sequence;
    }
    Ok(())
}

/// Refuses selective replacements that could erase user intent or tear one execution group.
pub(super) fn validate_compaction_range_sources(
    ranges: &[AgentCompactionRange],
    entries: &[TranscriptEntry],
) -> Result<()> {
    let mut previously_selected_groups = BTreeSet::new();
    for range in ranges {
        let selected = entries
            .iter()
            .filter(|entry| {
                entry.sequence >= range.first_sequence && entry.sequence <= range.through_sequence
            })
            .collect::<Vec<_>>();
        let consecutive = selected
            .windows(2)
            .all(|pair| pair[0].sequence.checked_add(1) == Some(pair[1].sequence));
        let selected_groups = selected
            .iter()
            .filter_map(|entry| {
                match mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content) {
                    Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
                        execution_group_id: Some(group),
                        ..
                    }) => Some(group),
                    _ => None,
                }
            })
            .collect::<BTreeSet<_>>();
        let mut group_ordinals = BTreeMap::new();
        let complete_groups = selected.iter().all(|entry| {
            let Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
                execution_group_id: Some(group),
                ordinal: Some(ordinal),
                ..
            }) = mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content)
            else {
                return false;
            };
            let previous = group_ordinals.insert(group, ordinal).unwrap_or(0_u64);
            ordinal == previous.saturating_add(1)
        });
        if selected.is_empty()
            || !consecutive
            || !complete_groups
            || !selected_groups.is_disjoint(&previously_selected_groups)
            || selected
                .first()
                .is_none_or(|entry| entry.sequence != range.first_sequence)
            || selected
                .last()
                .is_none_or(|entry| entry.sequence != range.through_sequence)
            || selected.iter().any(|entry| {
                !matches!(
                    (
                        entry.role,
                        mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content)
                    ),
                    (
                        mez_agent::transcript::TranscriptRole::System,
                        Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
                            execution_group_id: Some(_),
                            ordinal: Some(_),
                            ..
                        })
                    )
                )
            })
            || entries.iter().any(|entry| {
                (entry.sequence < range.first_sequence || entry.sequence > range.through_sequence)
                    && matches!(
                        mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content),
                        Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
                            execution_group_id: Some(group),
                            ..
                        }) if selected_groups.contains(&group)
                    )
            })
        {
            return Err(TranscriptStoreError::invalid_args(
                "compaction epoch selective range crosses exact or incomplete transcript history",
            ));
        }
        previously_selected_groups.extend(selected_groups);
    }
    Ok(())
}

/// Versioned authoritative metadata for one durable conversation.
///
/// The sidecar is the only durable source for user-selected objectives. It is
/// updated under the conversation lock so independent kind and objective
/// mutations cannot overwrite one another.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct ConversationMetadata {
    version: u64,
    conversation_kind: String,
    /// Immutable accounting provenance, never a runnable/control capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    budget_membership: Option<mez_agent::token_budget::BudgetMembership>,
    /// Immutable primary display identity; legacy roots backfill on activation only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    primary_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_objective: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_objective: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_conversation_id: Option<String>,
    #[serde(default)]
    subagent_lifetime: mez_agent::SubagentLifetime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_scope: Option<mez_agent::SubagentScopeDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allowed_actions: Option<AllowedActionSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_lineage: Option<mez_agent::SubagentSessionLineage>,
    /// Agent-scoped model profile name restored when this conversation resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_model_profile: Option<String>,
    /// Selection needed to re-materialize a runtime-generated agent profile.
    ///
    /// Present when the name above refers to a definition the runtime generated
    /// from an explicit spawn size or reasoning pair; a restored runtime rebuilds
    /// the same definition and deterministic name from these fields before the
    /// conversation's next turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_model_profile_selection: Option<AgentModelProfileSelection>,
    /// A committed compaction requires its summary/boundary sidecar for replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    compaction_epoch_required: bool,
    /// Original row placement is durable user state once imported or copied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    row_origins_required: bool,
}

/// Provider, model, and reasoning selection for one agent-scoped profile.
///
/// The fields are the ones the runtime-generated profile name is derived from,
/// so re-materializing this selection reproduces the exact profile identity the
/// child was created with instead of silently falling back to another target.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentModelProfileSelection {
    /// Provider that served the generated definition.
    pub provider: String,
    /// Model that served the generated definition.
    pub model: String,
    /// Reasoning profile requested for the generated definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_profile: Option<String>,
    /// Latency preference requested for the generated definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_preference: Option<String>,
    /// Provider options carried by the generated definition.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_options: BTreeMap<String, String>,
    /// Raw capability metadata needed to rematerialize model-specific behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    /// Effective typed capabilities captured for the selected model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_capabilities: Option<mez_agent::ModelCapabilities>,
    /// Whether the profile requires multimodal input, when captured by this format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multimodal_required: Option<bool>,
    /// Failover safety tier captured for the selected profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_tier: Option<String>,
}

/// Rejects incomplete child sidecars while preserving true legacy root
/// conversations, which predate every child-contract field.
fn validate_conversation_metadata_contract(metadata: &ConversationMetadata) -> Result<()> {
    if let Some(member) = &metadata.budget_membership {
        if metadata.version < 6 {
            return Err(TranscriptStoreError::invalid_args(
                "legacy metadata cannot qualify budget membership",
            ));
        }
        member.validate()?;
    }
    if let Some(name) = metadata.primary_display_name.as_deref()
        && (metadata.conversation_kind != "root"
            || name.is_empty()
            || name.len() > 128
            || name.chars().any(|ch| ch.is_control() || ch.is_whitespace()))
    {
        return Err(TranscriptStoreError::invalid_args(
            "invalid primary agent display identity",
        ));
    }
    if let Some(profile) = metadata.agent_model_profile.as_deref() {
        if profile.trim().is_empty() {
            return Err(TranscriptStoreError::invalid_args(
                "conversation metadata agent model profile must not be empty",
            ));
        }
        if let Some(selection) = metadata.agent_model_profile_selection.as_ref()
            && (selection.provider.trim().is_empty() || selection.model.trim().is_empty())
        {
            return Err(TranscriptStoreError::invalid_args(
                "conversation metadata agent model selection requires a provider and model",
            ));
        }
    } else if metadata.agent_model_profile_selection.is_some() {
        return Err(TranscriptStoreError::invalid_args(
            "conversation metadata agent model selection requires a profile name",
        ));
    }
    match metadata.conversation_kind.as_str() {
        "root" => {
            if metadata.subagent_lineage.is_some()
                || metadata.parent_objective.is_some()
                || metadata.parent_conversation_id.is_some()
                || metadata.subagent_lifetime != mez_agent::SubagentLifetime::Task
                || metadata.subagent_scope.is_some()
            {
                return Err(TranscriptStoreError::invalid_args(
                    "root conversation metadata cannot contain subagent lifecycle metadata",
                ));
            }
            if let Some(allowed_actions) = metadata.allowed_actions.as_ref() {
                allowed_actions
                    .validate_persisted()
                    .map_err(TranscriptStoreError::invalid_args)?;
            }
        }
        "subagent" => {
            if metadata.version == 1
                && (metadata.subagent_lineage.is_none() || metadata.allowed_actions.is_none())
            {
                return Ok(());
            }
            let lineage = metadata.subagent_lineage.as_ref().ok_or_else(|| {
                TranscriptStoreError::invalid_state(
                    "subagent conversation cannot restore without durable lineage",
                )
            })?;
            lineage
                .validate_persisted()
                .map_err(TranscriptStoreError::invalid_args)?;
            let allowed_actions = metadata.allowed_actions.as_ref().ok_or_else(|| {
                TranscriptStoreError::invalid_state(
                    "subagent conversation cannot restore without durable action catalog",
                )
            })?;
            allowed_actions
                .validate_persisted()
                .map_err(TranscriptStoreError::invalid_args)?;
            if lineage.terminal && allowed_actions.contains(mez_agent::AllowedAction::SpawnAgent) {
                return Err(TranscriptStoreError::invalid_args(
                    "terminal subagent conversation metadata cannot contain spawn_agent",
                ));
            }
            if metadata.subagent_lifetime == mez_agent::SubagentLifetime::Persistent {
                let objective = metadata.parent_objective.as_deref().ok_or_else(|| {
                    TranscriptStoreError::invalid_state(
                        "persistent subagent conversation requires a parent objective",
                    )
                })?;
                mez_agent::messaging::normalize_objective(objective)?;
                let parent_conversation_id =
                    metadata.parent_conversation_id.as_deref().ok_or_else(|| {
                        TranscriptStoreError::invalid_state(
                            "persistent subagent conversation requires a parent conversation",
                        )
                    })?;
                validate_conversation_id(parent_conversation_id)?;
                if metadata.subagent_scope.is_none() {
                    return Err(TranscriptStoreError::invalid_state(
                        "persistent subagent conversation requires a durable scope declaration",
                    ));
                }
            } else if metadata.subagent_scope.is_some() {
                return Err(TranscriptStoreError::invalid_state(
                    "task subagent conversation cannot contain persistent scope metadata",
                ));
            }
        }
        _ => {
            return Err(TranscriptStoreError::invalid_args(
                "invalid conversation metadata kind",
            ));
        }
    }
    Ok(())
}

/// Records a root TSV move that can be rolled back before metadata commits.
///
/// The state is created immediately after the rename. This keeps the legacy
/// payload recoverable when a subsequent permission update fails.
struct LegacyTranscriptPromotion {
    legacy_path: PathBuf,
    transcript_path: PathBuf,
}

/// Reconciliation may move only a legacy archive it has already validated.
enum LegacyRawPromotion<'a> {
    Discover,
    Preserve,
    Checked(&'a std_fs::File),
}

/// Defines the SESSION PRESENTATION FILE NAME const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const SESSION_PRESENTATION_FILE_NAME: &str = "presentation.tsv";
/// Defines the presentation sequence index file name for this subsystem.
///
/// A qualified index records a high-water mark, not a write acknowledgement.
/// A legacy decimal index recorded the last row, not necessarily the highest.
const SESSION_PRESENTATION_INDEX_FILE_NAME: &str = "presentation-index.tsv";
const PRESENTATION_INDEX_VERSION: &str = "mez-presentation-frontier/1";
/// Defines the compressed presentation history file name for this subsystem.
///
/// The file is append-only and may contain any number of concatenated zstd
/// frames. The active cleartext tail remains in `presentation.tsv`.
const SESSION_PRESENTATION_COMPRESSED_FILE_NAME: &str = "presentation.tsv.zst";

/// Publication witness for one in-flight compressed presentation frame.
const SESSION_PRESENTATION_COMPACTION_FILE_NAME: &str = "presentation-compaction.witness";

/// Durable staging copy of a cleartext tail whose retirement is in progress.
const SESSION_PRESENTATION_RETIRING_FILE_NAME: &str = "presentation.tsv.retiring";

/// Witness record format version; unknown versions are not evidence.
const PRESENTATION_COMPACTION_WITNESS_FORMAT: u32 = 1;

/// Exact publication evidence for one compressed presentation frame.
///
/// Compaction appends a frame and only then retires the cleartext source it
/// copied. Without this record an interrupted publication is indistinguishable
/// from corruption, and a synced frame whose tail truncate never ran replays its
/// occurrences twice. The record names the exact frame range and the digest of
/// the source it consumed, so recovery keeps committed frames, discards only a
/// proven-uncommitted suffix, and retires the overlap only when the cleartext
/// tail prefix is proven to be that same source.
#[derive(Debug, Clone)]
struct PresentationCompactionWitness {
    /// Byte offset in the compressed history where this frame begins.
    frame_offset: u64,
    /// Exact number of frame bytes this publication writes.
    frame_length: u64,
    /// Number of cleartext bytes the frame consumed.
    source_bytes: u64,
    /// Digest of exactly those consumed cleartext bytes.
    source_digest: String,
}

impl PresentationCompactionWitness {
    /// Encodes the record for durable publication before the frame exists.
    fn encode(&self) -> String {
        format!(
            "format={PRESENTATION_COMPACTION_WITNESS_FORMAT}\nframe_offset={}\nframe_length={}\nsource_bytes={}\nsource_digest={}\n",
            self.frame_offset, self.frame_length, self.source_bytes, self.source_digest
        )
    }

    /// Decodes one record, treating unknown or partial records as absent evidence.
    fn decode(text: &str) -> Option<Self> {
        let mut format = None;
        let mut frame_offset = None;
        let mut frame_length = None;
        let mut source_bytes = None;
        let mut source_digest = None;
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key {
                "format" => format = value.parse::<u32>().ok(),
                "frame_offset" => frame_offset = value.parse::<u64>().ok(),
                "frame_length" => frame_length = value.parse::<u64>().ok(),
                "source_bytes" => source_bytes = value.parse::<u64>().ok(),
                "source_digest" => source_digest = Some(value.to_string()),
                _ => {}
            }
        }
        if format? != PRESENTATION_COMPACTION_WITNESS_FORMAT {
            return None;
        }
        let frame_offset = frame_offset?;
        let frame_length = frame_length?;
        let source_bytes = source_bytes?;
        let source_digest = source_digest?;
        if frame_length == 0
            || source_bytes == 0
            || source_digest.len() != 64
            || !source_digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        Some(Self {
            frame_offset,
            frame_length,
            source_bytes,
            source_digest,
        })
    }

    /// Returns the first byte after this frame, or `None` on range overflow.
    fn frame_end(&self) -> Option<u64> {
        self.frame_offset.checked_add(self.frame_length)
    }

    /// Returns whether the compressed history holds this whole frame yet.
    fn frame_is_committed(&self, compressed_len: u64) -> bool {
        self.frame_end().is_some_and(|end| compressed_len >= end)
    }

    /// Returns the proven consumed prefix length of one cleartext tail.
    fn verified_source_prefix(&self, tail: &[u8]) -> Option<usize> {
        let retired = usize::try_from(self.source_bytes).ok()?;
        if tail.len() < retired {
            return None;
        }
        (presentation_compaction_digest(&tail[..retired]) == self.source_digest).then_some(retired)
    }
}

/// Returns the digest recorded for one presentation compaction source.
fn presentation_compaction_digest(source: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(source);
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Durable staging record for a cleartext tail whose retirement is in progress.
///
/// The record carries the exact publication identity it belongs to, so a stage left
/// behind by one generation can never be mistaken for the source of another. A
/// stage whose identity does not match the live witness is an orphan and carries no
/// authority.
#[derive(Debug, Clone)]
struct PresentationRetirementStage {
    /// Publication identity this staged source belongs to.
    identity: PresentationCompactionWitness,
    /// Complete pre-retirement cleartext tail for that publication.
    source: Vec<u8>,
}

impl PresentationRetirementStage {
    /// Encodes the identity header followed by the exact staged source bytes.
    fn encode(&self) -> Vec<u8> {
        let mut bytes = self.identity.encode().into_bytes();
        bytes.extend_from_slice(b"stage=complete\n\n");
        bytes.extend_from_slice(&self.source);
        bytes
    }

    /// Decodes one staged record, rejecting incomplete or inconsistent content.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let separator = b"stage=complete\n\n";
        let split = bytes
            .windows(separator.len())
            .position(|window| window == separator)?;
        let header = std::str::from_utf8(&bytes[..split]).ok()?;
        let identity = PresentationCompactionWitness::decode(header)?;
        let source = bytes[split + separator.len()..].to_vec();
        // The authenticated identity covers only the consumed prefix; a staged tail
        // may legitimately also hold rows appended after the interruption.
        if source.len() < usize::try_from(identity.source_bytes).ok()? {
            return None;
        }
        Some(Self { identity, source })
    }
}
/// Defines the ACTIVE AGENT SESSION METADATA FILE NAME const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const ACTIVE_AGENT_SESSION_METADATA_FILE_NAME: &str = "active-agent-sessions.tsv";
/// Root-owned TSV files that are not legacy conversation transcripts.
///
/// Their stems satisfy the conversation-id grammar, so migration and exact
/// lookup must reserve them explicitly instead of classifying by extension.
const ROOT_CONTROL_TSV_FILE_NAMES: [&str; 3] = [
    history::LEGACY_AGENT_HISTORY_FILE_NAME,
    history::LEGACY_COMMAND_HISTORY_FILE_NAME,
    ACTIVE_AGENT_SESSION_METADATA_FILE_NAME,
];
/// Versioned root-level index containing durable user-assigned session names.
const NAMED_AGENT_SESSIONS_FILE_NAME: &str = "named-sessions.json";
/// Advisory lock serializing named-session index updates.
const NAMED_AGENT_SESSIONS_LOCK_FILE_NAME: &str = ".named-sessions.json.lock";
/// Current durable named-session index schema version.
const NAMED_AGENT_SESSIONS_VERSION: u64 = 1;
/// Versioned root-level index containing bounded objective title mirrors.
const SESSION_OBJECTIVE_MIRRORS_FILE_NAME: &str = "session-objectives.json";
/// Advisory lock serializing objective title mirror index updates.
const SESSION_OBJECTIVE_MIRRORS_LOCK_FILE_NAME: &str = ".session-objectives.json.lock";
/// Atomic-replacement temporary file for the objective title mirror index.
const SESSION_OBJECTIVE_MIRRORS_TEMP_FILE_NAME: &str = ".session-objectives.json.tmp";
/// Current durable objective title mirror index schema version.
const SESSION_OBJECTIVE_MIRRORS_VERSION: u64 = 1;
/// Maximum accepted objective title mirror index size in bytes.
pub(super) const SESSION_OBJECTIVE_MIRRORS_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Bounded quarantine name for one unreadable objective title mirror index.
const SESSION_OBJECTIVE_MIRRORS_QUARANTINE_FILE_NAME: &str = ".session-objectives.json.unreadable";
/// Maximum number of objective title mirrors retained in the persisted index.
///
/// The index is a display cache: at this bound each new mirror write drops the
/// oldest retained mirrors, so growth from conversations that never enter the
/// catalog stays bounded. The bound comfortably covers a typical retained
/// session set while keeping the encoded index far below the byte bound (about
/// 600 KiB at this count for bounded objectives), so the byte bound stays a
/// guard rather than the trigger that disables mirroring.
pub(super) const SESSION_OBJECTIVE_MIRRORS_MAX_ENTRIES: usize = 4_096;
/// Hard bound for live optional registrations shared by store clones. Refusal
/// never evicts a live deletion fence; dead/revoked registrations are reusable.
const SESSION_OBJECTIVE_MIRROR_REGISTRATIONS_MAX: usize = 4_096;
/// Maximum accepted length of one bounded mirror recovery diagnostic.
const SESSION_OBJECTIVE_MIRROR_RECOVERY_REASON_MAX_CHARS: usize = 160;
/// Versioned root-level index containing bounded generated session titles.
///
/// Generated titles live in their own sidecar so the objective mirror keeps its
/// single-writer invariant of being written only from the published objective.
const SESSION_TITLE_MIRRORS_FILE_NAME: &str = "session-titles.json";
/// Advisory lock serializing generated-title mirror index updates.
const SESSION_TITLE_MIRRORS_LOCK_FILE_NAME: &str = ".session-titles.json.lock";
/// Atomic-replacement temporary file for the generated-title mirror index.
const SESSION_TITLE_MIRRORS_TEMP_FILE_NAME: &str = ".session-titles.json.tmp";
/// Current durable generated-title mirror index schema version.
const SESSION_TITLE_MIRRORS_VERSION: u64 = 1;
/// Maximum accepted generated-title mirror index size in bytes.
pub(super) const SESSION_TITLE_MIRRORS_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Bounded quarantine name for one unreadable generated-title mirror index.
const SESSION_TITLE_MIRRORS_QUARANTINE_FILE_NAME: &str = ".session-titles.json.unreadable";
/// Maximum number of generated-title mirrors retained in the persisted index.
///
/// The index is a display cache: at this bound each new title write drops the
/// oldest retained titles, so growth from conversations that never enter the
/// catalog stays bounded. The byte bound stays a read-side guard.
pub(super) const SESSION_TITLE_MIRRORS_MAX_ENTRIES: usize = 4_096;
/// Maximum accepted length of one bounded generated-title recovery diagnostic.
const SESSION_TITLE_MIRROR_RECOVERY_REASON_MAX_CHARS: usize = 160;
/// Maximum conversations one handle remembers as deleted.
///
/// The tombstones only protect a late settle from re-inserting a title for a
/// conversation deleted in this process, so a bounded newest-last list is
/// enough and keeps the per-handle state small.
const SESSION_TITLE_MIRROR_DELETED_MAX_ENTRIES: usize = 1_024;
/// Maximum accepted session-name length in Unicode scalar values.
const MAX_AGENT_SESSION_NAME_CHARS: usize = mez_agent::transcript::MAX_SESSION_TITLE_CHARS;
/// Defines the DEFAULT TRANSCRIPT TAIL READ BYTES const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const DEFAULT_TRANSCRIPT_TAIL_READ_BYTES: u64 = 2 * 1024 * 1024;
/// Defines the cleartext presentation tail size that triggers compression.
///
/// Keeping recent rows cleartext makes ordinary appends simple, while moving
/// larger historical tails into concatenated zstd frames bounds disk usage.
pub(super) const PRESENTATION_CLEAR_TAIL_COMPACT_BYTES: u64 = 256 * 1024;

/// Maximum saved agent conversations retained by default for `/resume`.
pub const DEFAULT_SAVED_AGENT_SESSION_LIMIT: usize = 10_000;
/// Maximum age of an active saved conversation since its latest durable activity.
pub const DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS: u64 = 90;

/// Returns the built-in active saved-session retention policy.
const fn default_saved_session_retention_policy() -> SavedSessionRetentionPolicy {
    SavedSessionRetentionPolicy {
        max_active_sessions: DEFAULT_SAVED_AGENT_SESSION_LIMIT,
        retention_days: DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS,
    }
}

impl AgentTranscriptStore {
    /// Creates a store under the standard config-root agent-session directory.
    pub fn under_config_root(config_root: impl Into<PathBuf>) -> Self {
        Self {
            handle_identity: Arc::new(()),
            raw_frontiers: Default::default(),
            root: config_root.into().join("agent-sessions"),
            saved_session_retention: default_saved_session_retention_policy(),
            presentation_compaction_threshold: PRESENTATION_CLEAR_TAIL_COMPACT_BYTES,
            legacy_replay_cache: Default::default(),
            replay_header_cache: Default::default(),
            replay_tail_cache: Default::default(),
            session_objective_mirrors: Arc::new(Mutex::new(
                SessionObjectiveMirrorHandleState::default(),
            )),
            session_title_mirrors: Arc::new(Mutex::new(SessionTitleMirrorHandleState::default())),
            session_title_mirror_max_entries: SESSION_TITLE_MIRRORS_MAX_ENTRIES,
            #[cfg(any(test, feature = "test-support"))]
            fail_metadata_write_after_promotion: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_legacy_promotion_permissions_after_rename: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_archive_recovery_journal_removal: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_fork_cleanup: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            archive_recovery_read_barrier: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            restart_intervening_append: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            check_restart_replay_lease: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fork_lock_contention: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            presentation_lock_barrier: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            receipt_enumeration_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            matched_raw_repair_barrier: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            fail_agent_session_metadata_write: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            catalog_upsert_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            receipt_settlement_scan_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            receipt_directory_creation_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            receipt_publication_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            raw_extension_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            legacy_promotion_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            row_origins_publication_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            row_origins_creation_barrier: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            active_metadata_fault: Arc::new(AtomicU8::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            fail_compaction_epoch_write: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            replay_epoch_fault: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            fail_compaction_epoch_before_rename: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_compaction_epoch_before_marker: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_next_transcript_append: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            custody_receipt_publication_fault: Arc::new(AtomicU8::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            fail_transcript_append_attempts: Arc::new(AtomicU8::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            fail_transcript_append_after_first: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_transcript_append_before_sync: Arc::new(AtomicBool::new(false)),
            recorded_presentation: false,
            presentation_root: None,
            presentation_attempt: None,
            #[cfg(any(test, feature = "test-support"))]
            tear_next_presentation_batch: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            stop_presentation_batch_after_first_row: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            panic_after_presentation_append: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_transcript_append_before_summary: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_transcript_append_before_catalog: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_subagent_contract_catalog_upsert: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fail_user_objective_read_countdown: Arc::new(AtomicU8::new(0)),
        }
    }

    /// Creates a store rooted at a specific directory.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            handle_identity: Arc::new(()),
            raw_frontiers: Default::default(),
            root: root.into(),
            saved_session_retention: default_saved_session_retention_policy(),
            presentation_compaction_threshold: PRESENTATION_CLEAR_TAIL_COMPACT_BYTES,
            legacy_replay_cache: Default::default(),
            replay_header_cache: Default::default(),
            replay_tail_cache: Default::default(),
            session_objective_mirrors: Arc::new(Mutex::new(
                SessionObjectiveMirrorHandleState::default(),
            )),
            session_title_mirrors: Arc::new(Mutex::new(SessionTitleMirrorHandleState::default())),
            session_title_mirror_max_entries: SESSION_TITLE_MIRRORS_MAX_ENTRIES,
            fail_metadata_write_after_promotion: Arc::new(AtomicBool::new(false)),
            fail_legacy_promotion_permissions_after_rename: Arc::new(AtomicBool::new(false)),
            fail_archive_recovery_journal_removal: Arc::new(AtomicBool::new(false)),
            fail_fork_cleanup: Arc::new(AtomicBool::new(false)),
            archive_recovery_read_barrier: Arc::new(Mutex::new(None)),
            restart_intervening_append: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            check_restart_replay_lease: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            fork_lock_contention: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            presentation_lock_barrier: Arc::new(Mutex::new(None)),
            receipt_enumeration_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            matched_raw_repair_barrier: Arc::new(Mutex::new(None)),
            fail_agent_session_metadata_write: Arc::new(AtomicBool::new(false)),
            fail_compaction_epoch_write: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            catalog_upsert_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            receipt_settlement_scan_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            receipt_directory_creation_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            receipt_publication_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            raw_extension_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            legacy_promotion_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            row_origins_publication_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            row_origins_creation_barrier: Arc::new(Mutex::new(None)),
            replay_epoch_fault: Arc::new(Mutex::new(None)),
            active_metadata_fault: Arc::new(AtomicU8::new(0)),
            fail_compaction_epoch_before_rename: Arc::new(AtomicBool::new(false)),
            fail_compaction_epoch_before_marker: Arc::new(AtomicBool::new(false)),
            fail_next_transcript_append: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            custody_receipt_publication_fault: Arc::new(AtomicU8::new(0)),
            fail_transcript_append_attempts: Arc::new(AtomicU8::new(0)),
            fail_transcript_append_after_first: Arc::new(AtomicBool::new(false)),
            fail_transcript_append_before_sync: Arc::new(AtomicBool::new(false)),
            recorded_presentation: false,
            presentation_root: None,
            presentation_attempt: None,
            tear_next_presentation_batch: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            stop_presentation_batch_after_first_row: Arc::new(AtomicBool::new(false)),
            panic_after_presentation_append: Arc::new(AtomicBool::new(false)),
            fail_transcript_append_before_summary: Arc::new(AtomicBool::new(false)),
            fail_transcript_append_before_catalog: Arc::new(AtomicBool::new(false)),
            fail_subagent_contract_catalog_upsert: Arc::new(AtomicBool::new(false)),
            fail_user_objective_read_countdown: Arc::new(AtomicU8::new(0)),
        }
    }

    /// Returns this test store with a smaller presentation compaction threshold.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_presentation_compaction_threshold(mut self, threshold: u64) -> Result<Self> {
        if threshold == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "presentation compaction threshold must be greater than zero",
            ));
        }
        self.presentation_compaction_threshold = threshold;
        Ok(self)
    }

    /// Returns this test store with a smaller generated-title mirror cap.
    ///
    /// The production cap is thousands of entries; focused tests lower it so
    /// bounded compaction is observable without thousands of writes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_session_title_mirror_max_entries(mut self, max_entries: usize) -> Result<Self> {
        if max_entries == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "session title mirror cap must be greater than zero",
            ));
        }
        self.session_title_mirror_max_entries = max_entries;
        Ok(self)
    }

    /// Causes the next metadata write after legacy promotion to fail in focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_metadata_write_after_promotion(&self) {
        self.fail_metadata_write_after_promotion
            .store(true, Ordering::SeqCst);
    }

    /// Causes the next promoted transcript permission update to fail after rename.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_legacy_promotion_permissions_after_rename(&self) {
        self.fail_legacy_promotion_permissions_after_rename
            .store(true, Ordering::SeqCst);
    }

    /// Causes the next archive recovery-journal cleanup to fail in focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_archive_recovery_journal_removal(&self) {
        self.fail_archive_recovery_journal_removal
            .store(true, Ordering::SeqCst);
    }

    /// Leaves a failed provisional fork for restart recovery in focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_fork_cleanup(&self) {
        self.fail_fork_cleanup.store(true, Ordering::SeqCst);
    }

    /// Causes the next agent-session metadata replacement to fail in focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_agent_session_metadata_write(&self) {
        self.fail_agent_session_metadata_write
            .store(true, Ordering::SeqCst);
    }

    /// Causes the next compaction-epoch sidecar replacement to fail in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_compaction_epoch_write(&self) {
        self.fail_compaction_epoch_write
            .store(true, Ordering::SeqCst);
    }

    /// Simulates an interrupted publication immediately before the epoch rename.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_compaction_epoch_before_rename(&self) {
        self.fail_compaction_epoch_before_rename
            .store(true, Ordering::SeqCst);
    }

    /// Simulates interruption after durable sidecar publication, before its marker.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_compaction_epoch_before_marker(&self) {
        self.fail_compaction_epoch_before_marker
            .store(true, Ordering::SeqCst);
    }

    /// Injects one failure before any transcript record is written.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_transcript_append(&self) {
        self.fail_next_transcript_append
            .store(true, Ordering::SeqCst);
    }

    /// Injects consecutive failures before transcript rows are written.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_transcript_append_attempts(&self, attempts: u8) {
        self.fail_transcript_append_attempts
            .store(attempts, Ordering::SeqCst);
    }

    /// Injects one failure after the first transcript batch row is durable.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_transcript_append_after_first(&self) {
        self.fail_transcript_append_after_first
            .store(true, Ordering::SeqCst);
    }

    /// Injects one failure after writing a row but before syncing it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_transcript_append_before_sync(&self) {
        self.fail_transcript_append_before_sync
            .store(true, Ordering::SeqCst);
    }

    /// Selects recorded ordinary batches on this test handle and its clones.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_recorded_presentation_for_tests(mut self) -> Self {
        self.recorded_presentation = true;
        self
    }

    /// Injects one short write in the next presentation batch on this store.
    #[cfg(any(test, feature = "test-support"))]
    pub fn tear_next_presentation_batch_for_tests(&self) {
        self.tear_next_presentation_batch
            .store(true, Ordering::SeqCst);
    }

    /// Drops the next successful async append result via a blocking-task panic.
    #[cfg(any(test, feature = "test-support"))]
    pub fn panic_after_presentation_append_for_tests(&self) {
        self.panic_after_presentation_append
            .store(true, Ordering::SeqCst);
    }

    /// Injects one failure after syncing a row but before its summary update.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_transcript_append_before_summary(&self) {
        self.fail_transcript_append_before_summary
            .store(true, Ordering::SeqCst);
    }

    /// Injects one failure after publishing a row's summary but before catalog update.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_transcript_append_before_catalog(&self) {
        self.fail_transcript_append_before_catalog
            .store(true, Ordering::SeqCst);
    }

    /// Causes the next child-contract catalog upsert to fail after metadata commits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_subagent_contract_catalog_upsert(&self) {
        self.fail_subagent_contract_catalog_upsert
            .store(true, Ordering::SeqCst);
    }

    /// Causes the second subsequent objective metadata read to fail in focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_second_subsequent_user_objective_read(&self) {
        self.fail_user_objective_read_countdown
            .store(2, Ordering::SeqCst);
    }

    /// Reports the remaining objective-read failure countdown in focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn user_objective_read_failure_countdown(&self) -> u8 {
        self.fail_user_objective_read_countdown
            .load(Ordering::SeqCst)
    }

    /// Atomically updates the active saved-conversation retention policy.
    pub fn set_saved_session_retention_policy(
        &mut self,
        policy: SavedSessionRetentionPolicy,
    ) -> Result<()> {
        if policy.max_active_sessions == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "saved agent session limit must be greater than zero",
            ));
        }
        if policy.retention_days == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "saved agent session retention days must be greater than zero",
            ));
        }
        self.saved_session_retention = policy;
        Ok(())
    }

    /// Returns the configured active saved-session retention policy.
    pub fn saved_session_retention_policy(&self) -> SavedSessionRetentionPolicy {
        self.saved_session_retention
    }

    /// Returns the immutable logical root key for optional mirror ownership.
    /// This performs no canonicalization, metadata lookup or filesystem I/O,
    /// and the key must never enter content-free cache diagnostics.
    pub fn objective_mirror_store_root(&self) -> &Path {
        &self.root
    }

    /// Returns the configured root without filesystem I/O, so callers can
    /// match destinations independently of retention and compaction settings.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Tests live handle provenance without I/O. A separately opened store at
    /// the same path does not share this identity. It is not physical path or
    /// descriptor evidence and must not be used to infer disjoint storage.
    pub fn shares_handle_identity(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handle_identity, &other.handle_identity)
    }

    /// Reports whether a conversation name can select a shared store directory
    /// or a root-owned legacy TSV on a case-insensitive volume. This only
    /// excludes candidates from parallel scheduling; it does not change lookup.
    pub fn conversation_uses_shared_namespace(&self, conversation_id: &str) -> bool {
        conversation_id.eq_ignore_ascii_case(super::archive::ARCHIVE_DIRECTORY_NAME)
            || ROOT_CONTROL_TSV_FILE_NAMES.iter().any(|name| {
                name.strip_suffix(".tsv")
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(conversation_id))
            })
    }

    /// Initializes and validates the rebuildable saved-conversation catalog.
    ///
    /// The first initialization imports existing filesystem metadata while
    /// retaining every transcript, presentation file, and sidecar in place.
    pub fn initialize(&self, now_unix_seconds: u64) -> Result<()> {
        catalog::initialize(self, now_unix_seconds)?;
        self.recover_archive_transactions()
    }

    /// Initializes discovery for ordinary Initial startup. A locally omitted
    /// raw source is returned to the caller for checked binding preservation;
    /// it is not imported as empty, and a partial import is retried next launch.
    pub fn initialize_for_initial_startup(
        &self,
        now_unix_seconds: u64,
        eligible: &BTreeSet<&str>,
    ) -> Result<BTreeMap<String, TranscriptStoreError>> {
        let refusals =
            catalog::initialize_with_initial_bindings(self, now_unix_seconds, Some(eligible))?;
        self.recover_archive_transactions()?;
        Ok(refusals)
    }

    /// Reconstructs the saved-conversation catalog from retained session files.
    pub fn rebuild_catalog(&self, now_unix_seconds: u64) -> Result<()> {
        catalog::rebuild(self, now_unix_seconds)?;
        self.recover_archive_transactions()
    }

    /// Returns bounded, read-only saved-session catalog health information.
    pub fn catalog_status(&self) -> SavedSessionCatalogStatus {
        catalog::status(self)
    }

    /// Returns the catalog database path for focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn catalog_path(&self) -> PathBuf {
        catalog::catalog_path(self)
    }

    /// Loads one exact saved session, repairing catalog divergence from its files.
    ///
    /// An unresumable version-one child reads as absent without deleting catalog
    /// state: this is a read path, and [`Self::enforce_saved_session_retention`]
    /// owns reclaiming those rows.
    pub fn saved_session(&self, conversation_id: &str) -> Result<Option<SavedAgentSession>> {
        validate_conversation_id(conversation_id)?;
        if self.active_delete_pending(conversation_id)? {
            return Ok(None);
        }
        if self.is_unrestorable_legacy_subagent(conversation_id)? {
            return Ok(None);
        }
        let mut session = match catalog::record(self, conversation_id)? {
            Some(record) if self.catalog_record_payloads_exist(conversation_id, &record)? => {
                record.session
            }
            _ => {
                catalog::note_exact_repair();
                raw_frontier::verify_directory(
                    &self.session_dir_for(conversation_id)?,
                    conversation_id,
                )?;
                self.upsert_catalog_from_files(conversation_id, None)?;
                let Some(record) = catalog::record(self, conversation_id)? else {
                    return Ok(None);
                };
                record.session
            }
        };
        self.attach_session_objective_titles(std::slice::from_mut(&mut session));
        Ok(Some(session))
    }

    /// Loads the most recently active root conversation through the catalog.
    ///
    /// The walk carries a keyset cursor: a row that cannot be resumed is skipped
    /// without deleting it, and the cursor keeps the walk bounded even when the
    /// indexed conversation kind is stale.
    pub fn latest_root_session(&self) -> Result<Option<SavedAgentSession>> {
        let mut cursor = None;
        while let Some(record) = catalog::latest_root_record(self, cursor.as_ref())? {
            let conversation_id = record.session.summary.conversation_id.clone();
            cursor = Some(catalog::RootRecordCursor::after(&record)?);
            match self.saved_session(&conversation_id)? {
                Some(session) if session.conversation_kind == AgentConversationKind::Root => {
                    return Ok(Some(session));
                }
                Some(_) | None => {}
            }
        }
        Ok(None)
    }

    /// Returns bounded root-session completion rows for one UUID prefix.
    pub fn root_session_completions(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<SavedAgentSession>> {
        let mut sessions = catalog::root_session_completions(self, prefix, limit)?;
        self.attach_session_objective_titles(&mut sessions);
        Ok(sessions)
    }

    /// Returns one bounded keyset page for saved-session browsing.
    ///
    /// Persisted objective title mirrors are attached after the indexed page is
    /// read: they are display metadata only, so ordering, filtering, and
    /// pagination stay entirely catalog-defined.
    pub fn query_saved_sessions(&self, query: &SavedSessionQuery) -> Result<SavedSessionPage> {
        let mut page = catalog::query_saved_sessions(self, query)?;
        self.attach_session_objective_titles(&mut page.sessions);
        Ok(page)
    }

    /// Loads one exact saved-session record from the catalog for focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn catalog_saved_session(
        &self,
        conversation_id: &str,
    ) -> Result<Option<SavedAgentSession>> {
        Ok(catalog::record(self, conversation_id)?.map(|record| record.session))
    }

    /// Verifies the payload files promised by one catalog row still exist.
    fn catalog_record_payloads_exist(
        &self,
        conversation_id: &str,
        record: &super::catalog::CatalogRecord,
    ) -> Result<bool> {
        if record.session.archived_at_unix_seconds.is_some() {
            return archived_payloads_exist(self, conversation_id);
        }
        let transcript_exists = if !record.has_transcript {
            true
        } else {
            match record.payload_layout {
                CatalogPayloadLayout::Directory => {
                    self.transcript_path_for(conversation_id)?.is_file()
                }
                CatalogPayloadLayout::LegacyTsv => {
                    self.legacy_transcript_path_for(conversation_id)?.is_file()
                }
            }
        };
        let presentation_exists = !record.has_presentation
            || self.presentation_path_for(conversation_id)?.is_file()
            || self
                .presentation_compressed_path_for(conversation_id)?
                .is_file();
        Ok(transcript_exists && presentation_exists)
    }

    /// Reconstructs and upserts one exact catalog row from retained files.
    ///
    /// This is the payload-first synchronization boundary used after ordinary
    /// session mutations and for lazy exact-lookup repair. It never enumerates
    /// the session root.
    pub(super) fn upsert_catalog_from_files(
        &self,
        conversation_id: &str,
        kind_override: Option<AgentConversationKind>,
    ) -> Result<bool> {
        self.upsert_catalog_from_files_checked(conversation_id, kind_override, &|| Ok(()))
    }

    /// Carries an existing producer's owner check across catalog waits.
    fn upsert_catalog_from_files_checked(
        &self,
        conversation_id: &str,
        kind_override: Option<AgentConversationKind>,
        check_owner: &impl Fn() -> Result<()>,
    ) -> Result<bool> {
        check_owner()?;
        let Some(mut candidate) =
            self.catalog_candidate_for_conversation(conversation_id, check_owner)?
        else {
            catalog::delete_checked(self, conversation_id, check_owner)?;
            return Ok(false);
        };
        if let Some(kind) = kind_override {
            candidate.conversation_kind = kind;
        }
        let catalog_updated_at = candidate
            .named_at_unix_seconds
            .unwrap_or(candidate.summary.last_created_at_unix_seconds)
            .max(candidate.summary.last_created_at_unix_seconds);
        catalog::upsert_checked(self, &candidate, catalog_updated_at, check_owner)?;
        Ok(true)
    }

    /// Reconstructs one exact candidate without scanning sibling sessions.
    fn catalog_candidate_for_conversation(
        &self,
        conversation_id: &str,
        check_owner: &impl Fn() -> Result<()>,
    ) -> Result<Option<CatalogCandidate>> {
        validate_conversation_id(conversation_id)?;
        if self.active_delete_pending(conversation_id)? {
            return Ok(None);
        }
        let existing = catalog::record_for_mutation_checked(self, conversation_id, check_owner)?;
        let named = self.read_named_sessions_index()?.remove(conversation_id);
        let session_dir = self.session_dir_for(conversation_id)?;
        let directory_transcript = session_dir.join(SESSION_TRANSCRIPT_FILE_NAME).is_file();
        let legacy_transcript = self.legacy_transcript_path_for(conversation_id)?.is_file();
        let has_transcript = directory_transcript || legacy_transcript;
        let has_presentation = session_dir.join(SESSION_PRESENTATION_FILE_NAME).is_file()
            || session_dir
                .join(SESSION_PRESENTATION_COMPRESSED_FILE_NAME)
                .is_file();
        if !has_transcript && !has_presentation {
            if let Some(candidate) = archived_catalog_candidate(self, conversation_id)? {
                return Ok(Some(candidate));
            }
            if self.user_objective(conversation_id)?.is_some() {
                return self.objective_only_catalog_candidate(conversation_id, named.as_ref());
            }
            return named
                .as_ref()
                .map(|named| self.named_only_catalog_candidate(named))
                .transpose();
        }
        let candidate = self.catalog_candidate_for_payload(
            conversation_id,
            has_transcript,
            has_presentation,
            if directory_transcript || !has_transcript {
                CatalogPayloadLayout::Directory
            } else {
                CatalogPayloadLayout::LegacyTsv
            },
            named.as_ref(),
        )?;
        if candidate.is_some() {
            return Ok(candidate);
        }
        let Some(existing) = existing.filter(|record| record.session.name.is_some()) else {
            return Ok(None);
        };
        let mut summary = existing.session.summary;
        summary.entries = 0;
        Ok(Some(CatalogCandidate {
            summary,
            name: None,
            named_at_unix_seconds: None,
            name_preferred: true,
            conversation_kind: existing.session.conversation_kind,
            has_transcript,
            has_presentation,
            payload_layout: if directory_transcript || !has_transcript {
                CatalogPayloadLayout::Directory
            } else {
                CatalogPayloadLayout::LegacyTsv
            },
            archived_at_unix_seconds: None,
            archive_compressed_bytes: None,
            archive_sha256: None,
        }))
    }

    /// Appends one validated transcript entry to its conversation file.
    ///
    /// Creates the store root when needed, updates private permissions, and
    /// syncs the file before returning.
    pub fn append(&self, entry: &TranscriptEntry) -> Result<()> {
        entry.validate()?;
        let _conversation_lock = self.acquire_conversation_lock(&entry.conversation_id)?;
        self.ensure_custody_receipts_settled_locked(&entry.conversation_id)?;
        self.check_peer_control_append_locked(
            &entry.conversation_id,
            std::iter::once(entry),
            std::iter::empty(),
        )?;
        self.append_one_locked(entry)?;
        Ok(())
    }

    /// Appends multiple validated transcript entries and returns bytes written.
    ///
    /// This preserves the same per-entry durability behavior as `append` while
    /// giving async persistence workers a single call that can report a useful
    /// byte count after executing off the runtime actor.
    pub fn append_many(&self, entries: &[TranscriptEntry]) -> Result<usize> {
        if entries
            .windows(2)
            .any(|pair| pair[0].conversation_id != pair[1].conversation_id)
        {
            return Err(TranscriptStoreError::invalid_args(
                "transcript append batch must contain one conversation",
            ));
        }
        #[cfg(any(test, feature = "test-support"))]
        self.check_transcript_append_failure_for_tests()?;
        let mut grouped = BTreeMap::<String, Vec<&TranscriptEntry>>::new();
        for entry in entries {
            entry.validate()?;
            grouped
                .entry(entry.conversation_id.clone())
                .or_default()
                .push(entry);
        }
        for group in grouped.values() {
            if group
                .windows(2)
                .any(|pair| pair[0].sequence.checked_add(1) != Some(pair[1].sequence))
            {
                return Err(TranscriptStoreError::invalid_args(
                    "transcript append batch must have contiguous ordered sequences",
                ));
            }
        }
        let mut bytes = 0usize;
        for (conversation_id, entries) in grouped {
            // Reconcile under the same lock as append: a failed batch may have
            // written its prefix before reporting an uncertain outcome.
            let _conversation_lock =
                self.acquire_conversation_lock(&conversation_id)
                    .map_err(|error| {
                        if bytes == 0 {
                            error.mark_local_transcript_precommit_retryable()
                        } else {
                            error
                        }
                    })?;
            self.ensure_custody_receipts_settled_locked(&conversation_id)?;
            self.check_peer_control_append_locked(
                &conversation_id,
                entries.iter().copied(),
                entries.iter().copied(),
            )?;
            bytes = bytes.saturating_add(self.append_conversation_rows_locked(
                &conversation_id,
                &entries,
                &_conversation_lock,
            )?);
            // Terminal audit evidence is durable now, but is not itself a
            // replay epoch. Validate original coverage outside the append lock;
            // this cannot publish another selective replacement. A pending old
            // transition keeps its receipt until explicit normalization.
            drop(_conversation_lock);
            if entries.iter().any(|entry| {
                entry.role == mez_agent::transcript::TranscriptRole::System
                    && entry.content.starts_with(super::compaction_handoff::MARKER)
            }) {
                self.validate_terminal_compaction_handoffs(&conversation_id)?;
            }
        }
        Ok(bytes)
    }

    /// Injects the same pre-write failures at ordinary and legacy append entry
    /// points, preserving actual retry and interrupted-publication coverage.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn check_transcript_append_failure_for_tests(&self) -> Result<()> {
        if consume_failure_countdown(&self.fail_transcript_append_attempts) > 0 {
            return Err(TranscriptStoreError::from(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected consecutive transcript append failure",
            )));
        }
        if self
            .fail_next_transcript_append
            .swap(false, Ordering::SeqCst)
        {
            return Err(TranscriptStoreError::from(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected transcript append failure before commit",
            ))
            .mark_local_transcript_precommit_retryable());
        }
        Ok(())
    }

    /// Reconciles one validated contiguous conversation span under its existing
    /// mutation lease. The caller owns row validation and the matching lease;
    /// exact uncertain prefixes are synced and their summary/catalog repaired.
    /// Empty spans do no I/O. Corrupt archives or conflicting rows fail closed.
    pub(super) fn append_conversation_rows_locked(
        &self,
        conversation_id: &str,
        entries: &[&TranscriptEntry],
        _lease: &std_fs::File,
    ) -> Result<usize> {
        self.reconcile_conversation_rows_locked(
            conversation_id,
            entries,
            _lease,
            false,
            None,
            || Ok(()),
        )
        .map(|(bytes, _)| bytes)
    }

    /// Retains the checked descriptor used to sync or write every nonempty
    /// span so ordinary settlement can verify that same physical source.
    /// Accounted batches retain their receipt until the final catalog update;
    /// other callers keep the per-row publication boundary.
    pub(super) fn reconcile_conversation_rows_locked(
        &self,
        conversation_id: &str,
        entries: &[&TranscriptEntry],
        lease: &std_fs::File,
        publish_catalog_at_batch_end: bool,
        extension: Option<ValidatedRawExtension>,
        check_admitted_root: impl Fn() -> Result<()>,
    ) -> Result<(usize, Option<ReconciledRawTranscript>)> {
        if entries.is_empty() {
            return Ok((0, None));
        }
        let mut bytes = 0usize;
        let present = extension.as_ref().map_or(0, |e| e.present);
        let cut = extension.as_ref().and_then(|e| e.source.cut.clone());
        // Retain a physical image for conversion even for an empty archive
        // or a mixed retry. Small legacy retries retain their strict scan.
        let verify_appended_image = publish_catalog_at_batch_end && cut.is_none();
        let (mut path, mut source, committed, matched, validated_raw) =
            if let Some(extension) = extension {
                if cut.is_none() && entries[0].sequence <= extension.committed {
                    return Err(TranscriptStoreError::invalid_state(
                        "validated transcript extension overlaps its admission prefix",
                    ));
                }
                (
                    extension.source.path,
                    Some(extension.source.file),
                    extension.committed,
                    entries.partition_point(|entry| entry.sequence <= extension.committed),
                    extension.digest,
                )
            } else {
                let path = self.selected_raw_path(conversation_id)?;
                let mut source = match std_fs::symlink_metadata(&path) {
                    Ok(_) => Some(self.reconciliation_reader(conversation_id, &path)?),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                // Validate the entire chronology, even for a receipt entirely inside
                // the archive. Compare only the claimed span, without retaining old rows.
                let mut matched = 0;
                let mut conflict = false;
                let mut validated_raw = Sha256::new();
                let committed = if let Some(file) = source.as_mut() {
                    Self::visit_validated_transcript_rows(
                        conversation_id,
                        file,
                        0,
                        Some(&mut validated_raw),
                        |row| {
                            if let Some(expected) = entries.get(matched)
                                && expected.sequence == row.sequence
                            {
                                conflict |= *expected != &row;
                                matched += 1;
                            }
                        },
                    )?
                } else {
                    0
                };
                if conflict {
                    return Err(TranscriptStoreError::conflict(
                        "transcript append sequence conflicts with durable contents",
                    ));
                }
                (path, source, committed, matched, validated_raw)
            };
        #[cfg(test)]
        if matched < entries.len() {
            let barrier = self.raw_extension_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier.observed.send(()).unwrap();
                barrier
                    .resume
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
        }
        // Source inspection may have outlasted the original lock selection.
        // Refuse an observed change before opening a writer or repairing RAW.
        check_admitted_root()?;
        self.check_acquired_conversation_lock(conversation_id, lease)?;
        let mut next_sequence = committed.saturating_add(1);
        let prefix_digest = validated_raw.clone().finalize().into();
        let mut appended_digest = verify_appended_image.then_some(validated_raw);
        for &entry in &entries[matched..] {
            if entry.sequence != next_sequence {
                return Err(if entry.sequence > next_sequence {
                    TranscriptStoreError::invalid_state(
                        "transcript append is waiting for an earlier durable entry",
                    )
                } else {
                    TranscriptStoreError::conflict(
                        "transcript append sequence conflicts with durable chronology",
                    )
                });
            }
            if bytes == 0 {
                let writer = self.open_reconciled_raw_writer(
                    conversation_id,
                    &path,
                    source.as_ref(),
                    lease,
                    &check_admitted_root,
                )?;
                if let Some(cut) = &cut {
                    cut.recheck(self, conversation_id, &writer.file, entries)?;
                    if writer.file.metadata()?.len() != cut.end + present {
                        return Err(TranscriptStoreError::conflict(
                            "interrupted RAW suffix changed",
                        ));
                    }
                    if !self.summary_matches_cut(conversation_id, cut)? {
                        self.repair_sealed_summary(conversation_id, &writer.file, cut)?;
                        check_admitted_root()?;
                        self.check_acquired_conversation_lock(conversation_id, lease)?;
                        cut.recheck(self, conversation_id, &writer.file, entries)?;
                    }
                } else if source.is_some() {
                    self.check_raw_image(
                        conversation_id,
                        &writer,
                        prefix_digest,
                        "transcript raw bytes changed before extension",
                    )?;
                    // On a legacy partial retry, a crash may have torn the
                    // derived sidecar. Repair before the next row consumes it.
                    if publish_catalog_at_batch_end
                        && matched != 0
                        && let Err(error) = self.read_summary_sidecar(conversation_id)
                    {
                        if error.kind() != TranscriptStoreErrorKind::InvalidArgs
                            && error.io_kind() != Some(std::io::ErrorKind::InvalidData)
                        {
                            return Err(error);
                        }
                        let mut input = &writer.file;
                        input.rewind()?;
                        let mut summary = ConversationSummaryAccumulator::default();
                        Self::visit_validated_transcript(conversation_id, input, |row| {
                            summary.observe(&row)
                        })?;
                        self.check_raw_image(
                            conversation_id,
                            &writer,
                            prefix_digest,
                            "transcript raw bytes changed during summary repair",
                        )?;
                        check_admitted_root()?;
                        self.check_acquired_conversation_lock(conversation_id, lease)?;
                        if let Some(mut summary) = summary.finish() {
                            summary.project_root =
                                saved_session_project_root(summary.directory.as_deref());
                            self.write_summary_sidecar(&summary)?;
                        }
                    }
                    // No-op retries, conflicts and gaps must leave the sealed
                    // generation intact. Only a real direct extension changes it.
                    if !publish_catalog_at_batch_end {
                        self.prepare_unindexed_append(conversation_id)?;
                    }
                }
                path = writer.path;
                source = Some(writer.file);
            }
            let file = source.as_mut().ok_or_else(|| {
                TranscriptStoreError::invalid_state("transcript extension has no raw writer")
            })?;
            check_admitted_root()?;
            self.check_selected_raw_transcript(conversation_id, &path, file)?;
            if cut.is_some() {
                bytes = self.write_sealed_suffix(&entries[matched..], file, present, || {
                    check_admitted_root()?;
                    self.check_acquired_conversation_lock(conversation_id, lease)
                })?;
                self.check_selected_raw_transcript(conversation_id, &path, file)?;
                break;
            }
            bytes = bytes.saturating_add(self.write_transcript_row_locked(
                entry,
                file,
                appended_digest.as_mut(),
            )?);
            if !publish_catalog_at_batch_end {
                self.publish_transcript_append_catalog(conversation_id)?;
            }
            self.check_selected_raw_transcript(conversation_id, &path, file)?;
            next_sequence = next_sequence.saturating_add(1);
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_transcript_append_after_first
                .swap(false, Ordering::SeqCst)
            {
                return Err(TranscriptStoreError::from(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "injected transcript append failure after first commit",
                )));
            }
        }
        if matched != 0 {
            // A visible record need not have survived sync or its summary
            // and catalog writes. Repair these under the append lock before
            // acknowledging an identical uncertain batch.
            #[cfg(test)]
            {
                let barrier = self.matched_raw_repair_barrier.lock().unwrap().take();
                if let Some(barrier) = barrier {
                    barrier.observed.send(()).unwrap();
                    barrier
                        .resume
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
            }
            let file = source.as_mut().ok_or_else(|| {
                TranscriptStoreError::invalid_state("matched transcript rows have no raw source")
            })?;
            check_admitted_root()?;
            self.check_acquired_conversation_lock(conversation_id, lease)?;
            self.check_selected_raw_transcript(conversation_id, &path, file)?;
            file.sync_all()?;
            #[cfg(test)]
            raw_frontier::WORK.with_borrow_mut(|w| w.syncs += 1);
            file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
            let current = match &cut {
                Some(cut) if bytes == 0 => self.summary_matches_cut(conversation_id, cut)?,
                Some(_) => true,
                None => false,
            };
            if !current {
                raw_frontier::verified_file(
                    &self.session_dir_for(conversation_id)?,
                    conversation_id,
                    true,
                )?;
                file.rewind()?;
                let mut summary = ConversationSummaryAccumulator::default();
                Self::visit_validated_transcript(conversation_id, &mut *file, |row| {
                    summary.observe(&row);
                })?;
                self.check_selected_raw_transcript(conversation_id, &path, file)?;
                if let Some(mut summary) = summary.finish() {
                    summary.project_root = saved_session_project_root(summary.directory.as_deref());
                    self.write_summary_sidecar(&summary)?;
                }
            }
            if !publish_catalog_at_batch_end {
                self.upsert_catalog_from_files(conversation_id, None)?;
                self.check_selected_raw_transcript(conversation_id, &path, file)?;
            }
        }
        if publish_catalog_at_batch_end {
            let file = source.as_ref().ok_or_else(|| {
                TranscriptStoreError::invalid_state("transcript catalog update has no raw source")
            })?;
            let check_owner = || {
                check_admitted_root()?;
                self.check_acquired_conversation_lock(conversation_id, lease)?;
                self.check_selected_raw_transcript(conversation_id, &path, file)
            };
            self.publish_transcript_append_catalog_checked(conversation_id, &check_owner)?;
            check_owner()?;
        }
        let appended_image = appended_digest
            .zip(entries.last())
            .map(|(digest, row)| (committed.max(row.sequence), digest.finalize().into()));
        Ok((
            bytes,
            source.map(|file| ReconciledRawTranscript {
                path,
                file,
                appended_image,
                cut,
            }),
        ))
    }

    /// Reads the authoritative compaction summary and replay boundary, if one exists.
    ///
    /// A malformed, mismatched, unsupported, or oversized sidecar is an error;
    /// callers must not silently replay only a shortened transcript suffix.
    #[cfg(any(test, feature = "test-support"))]
    pub fn compaction_epoch(
        &self,
        conversation_id: &str,
    ) -> Result<Option<super::types::AgentCompactionEpoch>> {
        validate_conversation_id(conversation_id)?;
        if !self
            .session_dir_for(conversation_id)?
            .join(COMPACTION_EPOCH_FILE_NAME)
            .exists()
            && self
                .read_compaction_epoch_unmigrated(conversation_id)?
                .is_none()
        {
            return Ok(None);
        }
        let _lease = self.acquire_conversation_lock(conversation_id)?;
        self.compaction_epoch_locked(conversation_id)
    }

    /// Reads or imports summary accounting while the caller already owns this
    /// conversation's mutation lease. Never recursively acquires `flock`.
    pub(super) fn compaction_epoch_locked(
        &self,
        conversation_id: &str,
    ) -> Result<Option<AgentCompactionEpoch>> {
        let Some(mut epoch) = self.read_compaction_epoch_unmigrated(conversation_id)? else {
            return Ok(None);
        };
        let changed = if matches!(epoch.version, 1 | 2) {
            epoch.import_legacy_summary_records()?;
            true
        } else {
            epoch.restore_summary_records()?
        };
        if changed {
            let path = self
                .session_dir_for(conversation_id)?
                .join(COMPACTION_EPOCH_FILE_NAME);
            super::compaction_records::replace_summary_record_epoch(&path, &epoch, || {
                #[cfg(any(test, feature = "test-support"))]
                if self
                    .fail_compaction_epoch_before_rename
                    .swap(false, Ordering::SeqCst)
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "injected compaction accounting failure before rename",
                    ));
                }
                Ok(())
            })?;
        }
        Ok(Some(epoch))
    }

    /// Decodes semantic authority without mutation. Discovery needs no summary
    /// cache and may already hold a publication lease through catalog upkeep;
    /// canonical replay must use the leased accounting import above instead.
    pub(super) fn read_compaction_epoch_unmigrated(
        &self,
        conversation_id: &str,
    ) -> Result<Option<AgentCompactionEpoch>> {
        self.read_compaction_epoch_over_rows(conversation_id, None)
    }

    /// Checks legacy authority against an already authenticated committed cut
    /// when the physical suffix still belongs to an interrupted receipt.
    pub(super) fn read_compaction_epoch_over_rows(
        &self,
        conversation_id: &str,
        committed: Option<&[TranscriptEntry]>,
    ) -> Result<Option<AgentCompactionEpoch>> {
        validate_conversation_id(conversation_id)?;
        let path = self
            .session_dir_for(conversation_id)?
            .join(COMPACTION_EPOCH_FILE_NAME);
        if !path.exists() {
            if self
                .read_conversation_metadata(conversation_id)
                .map_err(|error| {
                    TranscriptStoreError::invalid_state(format!(
                        "conversation objective metadata is unavailable: {}",
                        error.message()
                    ))
                })?
                .compaction_epoch_required
            {
                return Err(TranscriptStoreError::invalid_state(
                    "required compaction epoch sidecar is missing",
                ));
            }
            return Ok(None);
        }
        let encoded_bytes = path.metadata()?.len();
        if encoded_bytes > ACCOUNTED_COMPACTION_EPOCH_MAX_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "compaction epoch sidecar exceeds the accepted size limit",
            ));
        }
        let bytes = std_fs::read(path)?;
        let epoch: super::types::AgentCompactionEpoch =
            serde_json::from_slice(&bytes).map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "compaction epoch decode failed: {error}"
                ))
            })?;
        if !matches!(epoch.version, 1..=3)
            || (epoch.version != 3 && encoded_bytes > COMPACTION_EPOCH_MAX_BYTES)
            || epoch.conversation_id != conversation_id
            || (epoch.version == 1 && epoch.summary.trim().is_empty())
            || (epoch.version != 1 && epoch.summary.trim().is_empty() && epoch.ranges.is_empty())
            || epoch.summary.len() as u64 > COMPACTION_EPOCH_MAX_BYTES
            || (epoch.version == 1 && !epoch.ranges.is_empty())
            || (epoch.version != 3 && epoch.summary_records.is_some())
            || (epoch.version == 3 && epoch.summary_records.is_none())
        {
            return Err(TranscriptStoreError::invalid_args(
                "compaction epoch sidecar has invalid identity, version, or summary",
            ));
        }
        let next_sequence = match committed {
            Some(rows) => rows
                .last()
                .map_or(Some(1), |row| row.sequence.checked_add(1))
                .ok_or_else(|| {
                    TranscriptStoreError::invalid_state("transcript sequence exhausted")
                })?,
            None => self.next_sequence(conversation_id)?,
        };
        if epoch.through_sequence >= next_sequence {
            return Err(TranscriptStoreError::invalid_state(
                "compaction epoch replay boundary exceeds the durable transcript",
            ));
        }
        validate_compaction_ranges(&epoch.ranges, epoch.through_sequence, next_sequence)?;
        epoch.validate_summary_payload_size()?;
        if !epoch.ranges.is_empty() {
            match committed {
                Some(rows) => validate_compaction_range_sources(&epoch.ranges, rows)?,
                None => validate_compaction_range_sources(
                    &epoch.ranges,
                    &self.inspect(conversation_id)?,
                )?,
            }
        }
        Ok(Some(epoch))
    }

    /// Atomically commits the summary and the highest transcript sequence it replaces.
    ///
    /// The append-only transcript is not rewritten. The conversation lock
    /// serializes this boundary with transcript appends and other sidecar updates.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_compaction_epoch(
        &self,
        conversation_id: &str,
        through_sequence: u64,
        summary: &str,
    ) -> Result<()> {
        self.save_compaction_projection(
            AgentCompactionEpoch {
                summary_records: None,
                version: 1,
                conversation_id: conversation_id.to_string(),
                through_sequence,
                summary: summary.to_string(),
                ranges: Vec::new(),
            },
            None,
            None,
        )
    }

    /// Accepts a legacy prefix proposal only while its frozen committed source
    /// matches the archive. Nonempty selective ranges are retired and refuse
    /// before allocating records or changing any conversation state.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_compaction_ranges_with_proof(
        &self,
        epoch: AgentCompactionEpoch,
        frozen_rows: &[TranscriptEntry],
    ) -> Result<()> {
        self.save_compaction_projection(epoch, Some(frozen_rows), None)
    }

    /// Shares the crash-safe accounted publication boundary. Unaccounted direct
    /// producers establish their new records here; actual runtime proposals
    /// already carry their original accepted records.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_compaction_projection(
        &self,
        epoch: AgentCompactionEpoch,
        frozen_rows: Option<&[TranscriptEntry]>,
        baseline: Option<&Option<AgentCompactionEpoch>>,
    ) -> Result<()> {
        let _conversation_lock = self.acquire_conversation_lock(&epoch.conversation_id)?;
        self.save_compaction_projection_locked(epoch, frozen_rows, baseline)
    }

    /// Validates and publishes a legacy prefix while the caller owns its mutation
    /// lock. Selective publication is refused before mutation; typed epochs use
    /// their canonical publisher. Never recursively acquires another flock.
    pub(super) fn save_compaction_projection_locked(
        &self,
        mut epoch: AgentCompactionEpoch,
        frozen_rows: Option<&[TranscriptEntry]>,
        baseline: Option<&Option<AgentCompactionEpoch>>,
    ) -> Result<()> {
        if !epoch.ranges.is_empty() {
            return Err(TranscriptStoreError::invalid_state(
                "selective compaction publication is no longer supported; publish one canonical replay epoch",
            ));
        }
        self.check_replay_compatibility_locked(&epoch.conversation_id)?;
        if matches!(epoch.version, 1 | 2) && epoch.summary_records.is_none() {
            epoch.allocate_summary_records()?;
        }
        epoch.restore_summary_records()?;
        epoch.validate_summary_payload_size()?;
        let conversation_id = epoch.conversation_id.as_str();
        self.ensure_custody_receipts_settled_locked(conversation_id)?;
        let through_sequence = epoch.through_sequence;
        let summary = epoch.summary.as_str();
        validate_conversation_id(conversation_id)?;
        if (epoch.version == 1 && summary.trim().is_empty())
            || (epoch.version != 1 && summary.trim().is_empty() && epoch.ranges.is_empty())
            || summary.len() as u64 > COMPACTION_EPOCH_MAX_BYTES
        {
            return Err(TranscriptStoreError::invalid_args(
                "compaction epoch summary is empty or exceeds the accepted size limit",
            ));
        }
        let latest_sequence = match self.next_sequence(conversation_id) {
            Ok(next) => Some(next.saturating_sub(1)),
            Err(error) if error.kind() == TranscriptStoreErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(latest_sequence) = latest_sequence {
            if through_sequence > latest_sequence {
                return Err(TranscriptStoreError::invalid_args(
                    "compaction epoch boundary exceeds the durable transcript high-water mark",
                ));
            }
        } else if through_sequence != 0 {
            return Err(TranscriptStoreError::invalid_state(
                "compaction epoch boundary requires a durable transcript",
            ));
        }
        if latest_sequence.is_some() {
            // A matching selected range does not prove that unrelated committed
            // history survived. Check the complete archive under the same lock
            // before publishing an authoritative replay projection.
            self.validate_restored_transcript(conversation_id)?;
        }
        validate_compaction_ranges(
            &epoch.ranges,
            through_sequence,
            latest_sequence.unwrap_or(0).saturating_add(1),
        )?;
        let previous = self.compaction_epoch_locked(conversation_id)?;
        if baseline.is_some_and(|baseline| {
            !super::compaction_records::compaction_epochs_match(&previous, baseline)
        }) {
            return Err(TranscriptStoreError::conflict(
                "terminal compaction epoch changed before publication",
            ));
        }
        if !epoch.ranges.is_empty() {
            let committed = self.inspect(conversation_id)?;
            validate_compaction_range_sources(&epoch.ranges, &committed)?;
            if let Some(frozen_rows) = frozen_rows {
                let prior_ranges = previous
                    .as_ref()
                    .map_or(&[][..], |old| old.ranges.as_slice());
                let retains_prior_ranges = if baseline.is_some() {
                    prior_ranges.iter().all(|range| {
                        epoch
                            .ranges
                            .binary_search_by_key(&range.first_sequence, |range| {
                                range.first_sequence
                            })
                            .is_ok_and(|index| epoch.ranges[index] == *range)
                    })
                } else {
                    epoch.ranges.starts_with(prior_ranges)
                };
                if !retains_prior_ranges || epoch.ranges.len() <= prior_ranges.len() {
                    return Err(TranscriptStoreError::conflict(
                        "compaction publication no longer extends its prior ranges",
                    ));
                }
                if let Some(previous) = &previous {
                    epoch.validate_retained_summary_records(previous)?;
                }
                let selected = committed
                    .into_iter()
                    .filter(|row| {
                        epoch
                            .ranges
                            .iter()
                            .filter(|range| !prior_ranges.contains(range))
                            .any(|range| {
                                (range.first_sequence..=range.through_sequence)
                                    .contains(&row.sequence)
                            })
                    })
                    .collect::<Vec<_>>();
                if selected != frozen_rows {
                    return Err(TranscriptStoreError::conflict(
                        "compaction source changed before durable publication",
                    ));
                }
            }
        }
        if let Some(previous) = previous
            && through_sequence < previous.through_sequence
        {
            return Err(TranscriptStoreError::invalid_state(
                "compaction epoch replay boundary cannot move backwards",
            ));
        }
        let session_dir = self.ensure_session_dir(conversation_id)?;
        let path = session_dir.join(COMPACTION_EPOCH_FILE_NAME);
        let temp_path = session_dir.join(".compaction-epoch.json.tmp");
        let write_result = (|| {
            let encoded = serde_json::to_vec(&epoch).map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "compaction epoch encode failed: {error}"
                ))
            })?;
            if encoded.len().saturating_add(1) as u64 > ACCOUNTED_COMPACTION_EPOCH_MAX_BYTES {
                return Err(TranscriptStoreError::invalid_args(
                    "encoded compaction epoch exceeds the accepted size limit",
                ));
            }
            // A zero boundary can precede the first deferred append. Publish
            // its empty archive before the sidecar so a later missing archive
            // remains distinguishable from that legitimate first-write state.
            if latest_sequence.is_none() {
                let archive = self.transcript_path_for(conversation_id)?;
                let file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&archive)?;
                set_private_file_permissions(&archive)?;
                file.sync_all()?;
                std_fs::File::open(&session_dir)?.sync_all()?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp_path)?;
            file.write_all(&encoded)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            set_private_file_permissions(&temp_path)?;
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_compaction_epoch_write
                .swap(false, Ordering::SeqCst)
            {
                return Err(TranscriptStoreError::invalid_state(
                    "injected compaction epoch replacement failure",
                ));
            }
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_compaction_epoch_before_rename
                .swap(false, Ordering::SeqCst)
            {
                return Err(TranscriptStoreError::invalid_state(
                    "injected compaction epoch failure before rename",
                ));
            }
            std_fs::rename(&temp_path, &path)?;
            set_private_file_permissions(&path)?;
            std_fs::File::open(&session_dir)?.sync_all()?;
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_compaction_epoch_before_marker
                .swap(false, Ordering::SeqCst)
            {
                return Err(TranscriptStoreError::invalid_state(
                    "injected compaction epoch failure before marker",
                ));
            }
            // The first sidecar must be durable before metadata can require it.
            // A crash before the marker then leaves either the raw archive or
            // this complete epoch available for replay, never a missing claim.
            let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
            if !metadata.compaction_epoch_required {
                metadata.compaction_epoch_required = true;
                self.write_conversation_metadata_locked(conversation_id, &metadata)?;
                std_fs::File::open(&session_dir)?.sync_all()?;
            }
            Ok(())
        })();
        if write_result.is_err() {
            let _ = std_fs::remove_file(&temp_path);
        }
        write_result
    }

    /// Returns the durable agent-scoped model identity for one conversation.
    ///
    /// The identity is model identity only: it carries no authority, so it is
    /// stored apart from the child contract and never widens what a restored
    /// conversation may do.
    pub fn conversation_model_identity(
        &self,
        conversation_id: &str,
    ) -> Result<Option<(String, Option<AgentModelProfileSelection>)>> {
        let metadata = self.read_conversation_metadata(conversation_id)?;
        let Some(profile_name) = metadata.agent_model_profile else {
            return Ok(None);
        };
        Ok(Some((profile_name, metadata.agent_model_profile_selection)))
    }

    /// Persists the agent-scoped model identity restored when this conversation
    /// resumes.
    ///
    /// The runtime writes this when it installs the agent-scope override, so a
    /// later restart restores the model and reasoning level the conversation was
    /// created with instead of falling back to another target. The selection is
    /// written only for profiles the runtime generated; a configured profile is
    /// restored by name so configuration keeps winning.
    pub fn save_conversation_model_identity(
        &self,
        conversation_id: &str,
        profile_name: &str,
        selection: Option<&AgentModelProfileSelection>,
    ) -> Result<()> {
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        self.save_conversation_model_identity_locked(conversation_id, profile_name, selection)
    }

    /// Writes the model identity without reacquiring the conversation lane.
    fn save_conversation_model_identity_locked(
        &self,
        conversation_id: &str,
        profile_name: &str,
        selection: Option<&AgentModelProfileSelection>,
    ) -> Result<()> {
        validate_conversation_id(conversation_id)?;
        if profile_name.trim().is_empty() {
            return Err(TranscriptStoreError::invalid_args(
                "agent model profile name must not be empty",
            ));
        }
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        metadata.agent_model_profile = Some(profile_name.to_string());
        metadata.agent_model_profile_selection = selection.cloned();
        validate_conversation_metadata_contract(&metadata)?;
        self.write_conversation_metadata_locked(conversation_id, &metadata)
    }

    /// Atomically captures the immutable durable contract for one child conversation.
    pub fn save_subagent_conversation_contract(
        &self,
        conversation_id: &str,
        lineage: mez_agent::SubagentSessionLineage,
        allowed_actions: AllowedActionSet,
    ) -> Result<()> {
        self.save_subagent_conversation_contract_with_lifecycle(
            conversation_id,
            lineage,
            allowed_actions,
            None,
        )
    }

    /// Atomically captures a reusable child contract and its parent objective.
    pub fn save_persistent_subagent_conversation_contract(
        &self,
        conversation_id: &str,
        lineage: mez_agent::SubagentSessionLineage,
        allowed_actions: AllowedActionSet,
        parent_conversation_id: &str,
        objective: &str,
        scope: mez_agent::SubagentScopeDeclaration,
    ) -> Result<()> {
        validate_conversation_id(parent_conversation_id)?;
        let objective = mez_agent::messaging::normalize_objective(objective)?;
        self.save_subagent_conversation_contract_with_lifecycle(
            conversation_id,
            lineage,
            allowed_actions,
            Some((parent_conversation_id, objective.as_str(), scope)),
        )
    }

    /// Owns the single-lock child metadata transaction for both lifetimes.
    fn save_subagent_conversation_contract_with_lifecycle(
        &self,
        conversation_id: &str,
        lineage: mez_agent::SubagentSessionLineage,
        allowed_actions: AllowedActionSet,
        persistent: Option<(&str, &str, mez_agent::SubagentScopeDeclaration)>,
    ) -> Result<()> {
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        self.save_subagent_conversation_contract_locked(
            conversation_id,
            lineage,
            allowed_actions,
            persistent,
        )
    }

    /// Publishes the immutable contract while the caller owns the target lane.
    fn save_subagent_conversation_contract_locked(
        &self,
        conversation_id: &str,
        lineage: mez_agent::SubagentSessionLineage,
        allowed_actions: AllowedActionSet,
        persistent: Option<(&str, &str, mez_agent::SubagentScopeDeclaration)>,
    ) -> Result<()> {
        lineage
            .validate_persisted()
            .map_err(TranscriptStoreError::invalid_args)?;
        allowed_actions
            .validate_persisted()
            .map_err(TranscriptStoreError::invalid_args)?;
        if lineage.terminal && allowed_actions.contains(mez_agent::AllowedAction::SpawnAgent) {
            return Err(TranscriptStoreError::invalid_args(
                "terminal subagent conversation metadata cannot contain spawn_agent",
            ));
        }
        let metadata_path = self
            .session_dir_for(conversation_id)?
            .join(SESSION_METADATA_FILE_NAME);
        let previous_metadata = metadata_path
            .exists()
            .then(|| std_fs::read(&metadata_path))
            .transpose()?;
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        let (lifetime, parent_conversation_id, parent_objective, subagent_scope) = persistent
            .map_or(
                (mez_agent::SubagentLifetime::Task, None, None, None),
                |(parent_conversation_id, objective, scope)| {
                    (
                        mez_agent::SubagentLifetime::Persistent,
                        Some(parent_conversation_id.to_string()),
                        Some(objective.to_string()),
                        Some(scope),
                    )
                },
            );
        match (
            metadata.conversation_kind.as_str(),
            metadata.subagent_lineage.as_ref(),
            metadata.allowed_actions.as_ref(),
        ) {
            ("root", None, None) => {
                metadata.conversation_kind = "subagent".to_string();
                metadata.subagent_lineage = Some(lineage);
                metadata.allowed_actions = Some(allowed_actions);
                metadata.subagent_lifetime = lifetime;
                metadata.parent_conversation_id = parent_conversation_id;
                metadata.parent_objective = parent_objective;
                metadata.subagent_scope = subagent_scope;
            }
            ("subagent", Some(current_lineage), Some(current_actions))
                if current_lineage == &lineage
                    && current_actions == &allowed_actions
                    && metadata.subagent_lifetime == lifetime
                    && metadata.parent_conversation_id == parent_conversation_id
                    && metadata.parent_objective == parent_objective
                    && metadata.subagent_scope == subagent_scope =>
            {
                return Ok(());
            }
            ("subagent", _, _) => {
                return Err(TranscriptStoreError::invalid_state(
                    "subagent conversation contract is incomplete or cannot be overwritten",
                ));
            }
            ("root", _, _) => {
                return Err(TranscriptStoreError::invalid_state(
                    "root conversation contract cannot be converted into a subagent contract",
                ));
            }
            _ => {
                return Err(TranscriptStoreError::invalid_args(
                    "invalid conversation metadata kind",
                ));
            }
        }
        self.write_conversation_metadata_locked(conversation_id, &metadata)?;
        #[cfg(any(test, feature = "test-support"))]
        let catalog_result = if self
            .fail_subagent_contract_catalog_upsert
            .swap(false, Ordering::SeqCst)
        {
            Err(TranscriptStoreError::invalid_state(
                "injected subagent contract catalog upsert failure",
            ))
        } else {
            self.upsert_catalog_from_files(conversation_id, Some(AgentConversationKind::Subagent))
                .map(|_| ())
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let catalog_result = self
            .upsert_catalog_from_files(conversation_id, Some(AgentConversationKind::Subagent))
            .map(|_| ());
        if let Err(error) = catalog_result {
            self.restore_conversation_metadata_snapshot_locked(
                conversation_id,
                &metadata_path,
                previous_metadata.as_deref(),
            )?;
            return Err(error);
        }
        self.remove_archive_recovery_journal(conversation_id)?;
        Ok(())
    }

    /// Loads the durable lifetime of one child conversation.
    pub fn subagent_lifetime(&self, conversation_id: &str) -> Result<mez_agent::SubagentLifetime> {
        Ok(self
            .read_conversation_metadata(conversation_id)?
            .subagent_lifetime)
    }

    /// Loads the durable owner conversation of a persistent child.
    pub fn persistent_subagent_parent_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .read_conversation_metadata(conversation_id)?
            .parent_conversation_id)
    }

    /// Loads the parent-assigned persistent objective for a child.
    pub fn parent_objective(&self, conversation_id: &str) -> Result<Option<String>> {
        Ok(self
            .read_conversation_metadata(conversation_id)?
            .parent_objective)
    }

    /// Loads the durable narrowed scope of a persistent child.
    pub fn persistent_subagent_scope(
        &self,
        conversation_id: &str,
    ) -> Result<Option<mez_agent::SubagentScopeDeclaration>> {
        Ok(self
            .read_conversation_metadata(conversation_id)?
            .subagent_scope)
    }

    /// Resolves the durable objective precedence for one conversation.
    pub fn effective_persisted_objective(&self, conversation_id: &str) -> Result<Option<String>> {
        let metadata = self.read_conversation_metadata(conversation_id)?;
        Ok(metadata.user_objective.or(metadata.parent_objective))
    }

    /// Loads one conversation's durable origin, defaulting legacy sessions to root.
    pub fn conversation_kind(&self, conversation_id: &str) -> Result<AgentConversationKind> {
        let metadata = self.read_conversation_metadata(conversation_id)?;
        match metadata.conversation_kind.as_str() {
            "root" => Ok(AgentConversationKind::Root),
            "subagent" => Ok(AgentConversationKind::Subagent),
            _ => Err(TranscriptStoreError::invalid_args(
                "invalid conversation metadata kind",
            )),
        }
    }

    /// Loads the immutable action catalog owned by one durable conversation.
    /// Reads a primary identity without allocating during saved-session browsing.
    pub fn conversation_primary_display_name(
        &self,
        conversation_id: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .read_conversation_metadata(conversation_id)?
            .primary_display_name)
    }

    /// Captures one immutable primary identity under the conversation mutation lock.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_conversation_primary_display_name(
        &self,
        conversation_id: &str,
        name: &str,
    ) -> Result<()> {
        let _lock = self.acquire_conversation_lock(conversation_id)?;
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        if let Some(current) = &metadata.primary_display_name {
            if current == name {
                return Ok(());
            }
            return Err(TranscriptStoreError::invalid_state(
                "primary agent identity cannot be overwritten",
            ));
        }
        metadata.primary_display_name = Some(name.to_string());
        validate_conversation_metadata_contract(&metadata)?;
        self.write_conversation_metadata_locked(conversation_id, &metadata)
    }

    /// Loads the immutable action catalog owned by one durable conversation.
    ///
    /// Legacy conversation metadata has no catalog and returns `None`, letting
    /// the runtime capture the configured catalog at its next session boundary.
    pub fn conversation_allowed_actions(
        &self,
        conversation_id: &str,
    ) -> Result<Option<AllowedActionSet>> {
        Ok(self
            .read_conversation_metadata(conversation_id)?
            .allowed_actions)
    }

    /// Saves the immutable action catalog owned by one conversation.
    ///
    /// This sidecar is keyed by durable conversation identity rather than a
    /// replaceable pane binding, so inactive conversations retain their own
    /// catalog through later checkpoints and resumes. A catalog may be written
    /// exactly once; subsequent writes must be byte-for-byte equivalent.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_conversation_allowed_actions(
        &self,
        conversation_id: &str,
        allowed_actions: Option<AllowedActionSet>,
    ) -> Result<()> {
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        match (&metadata.allowed_actions, allowed_actions) {
            (None, Some(allowed_actions)) => {
                allowed_actions
                    .validate_persisted()
                    .map_err(TranscriptStoreError::invalid_args)?;
                metadata.allowed_actions = Some(allowed_actions);
            }
            (Some(current), Some(candidate)) if current == &candidate => return Ok(()),
            (None, None) => {
                return Err(TranscriptStoreError::invalid_args(
                    "conversation action catalog must be written with a nonempty catalog",
                ));
            }
            (Some(_), None) => {
                return Err(TranscriptStoreError::invalid_state(
                    "conversation action catalog cannot be cleared after capture",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(TranscriptStoreError::invalid_state(
                    "conversation action catalog cannot be overwritten after capture",
                ));
            }
        }
        self.write_conversation_metadata_locked(conversation_id, &metadata)
    }

    /// Restores a catalog value captured before a failed compound metadata write.
    ///
    /// This narrowly supports rollback of a newly-created root catalog when
    /// pane-binding metadata persistence fails after the catalog sidecar write.
    pub fn restore_conversation_allowed_actions(
        &self,
        conversation_id: &str,
        allowed_actions: Option<AllowedActionSet>,
    ) -> Result<()> {
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        if metadata.conversation_kind == "subagent" && allowed_actions.is_none() {
            return Err(TranscriptStoreError::invalid_state(
                "subagent conversation catalog cannot be removed",
            ));
        }
        metadata.allowed_actions = allowed_actions;
        self.write_conversation_metadata_locked(conversation_id, &metadata)
    }

    /// Loads durable spawned-session structural identity for one conversation.
    pub fn conversation_subagent_lineage(
        &self,
        conversation_id: &str,
    ) -> Result<Option<mez_agent::SubagentSessionLineage>> {
        let lineage = self
            .read_conversation_metadata(conversation_id)?
            .subagent_lineage;
        if let Some(lineage) = lineage.as_ref() {
            lineage
                .validate_persisted()
                .map_err(TranscriptStoreError::invalid_args)?;
        }
        Ok(lineage)
    }

    /// Returns the durable user-selected objective for one conversation.
    ///
    /// Missing metadata is a legacy root conversation with no override. The
    /// value is normalized before it reaches runtime precedence resolution, so
    /// corrupt objective metadata fails closed rather than being published.
    pub fn user_objective(&self, conversation_id: &str) -> Result<Option<String>> {
        #[cfg(any(test, feature = "test-support"))]
        if consume_failure_countdown(&self.fail_user_objective_read_countdown) == 1 {
            return Err(TranscriptStoreError::invalid_state(
                "injected second user objective metadata read failure",
            ));
        }
        let metadata = self.read_conversation_metadata(conversation_id)?;
        Ok(metadata
            .user_objective
            .as_deref()
            .map(mez_agent::messaging::normalize_objective)
            .transpose()?)
    }

    /// Atomically sets or clears one conversation's authoritative user objective.
    ///
    /// The same per-conversation lock and atomic sidecar replacement used for
    /// conversation kind writes preserve unrelated metadata fields when a kind
    /// update races with an objective update. `None` is the explicit clear API;
    /// protocol objective absence is handled above this persistence boundary.
    pub fn save_user_objective(
        &self,
        conversation_id: &str,
        objective: Option<&str>,
    ) -> Result<bool> {
        let objective = objective
            .map(mez_agent::messaging::normalize_objective)
            .transpose()?;
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        if metadata.user_objective == objective {
            return Ok(false);
        }
        metadata.user_objective = objective;
        self.write_conversation_metadata_locked(conversation_id, &metadata)?;
        // The sidecar is authoritative and has already been atomically
        // committed. The discovery catalog is rebuildable display metadata, so
        // refresh or recovery-journal cleanup failure must not make a completed
        // set or clear appear to have failed to its live MMP synchronization
        // caller. Startup replay idempotently removes any retained journal.
        let _ = self.upsert_catalog_from_files(conversation_id, None);
        let _ = self.remove_archive_recovery_journal(conversation_id);
        Ok(true)
    }

    /// Appends multiple validated transcript entries through Tokio filesystem
    /// I/O and returns bytes written.
    ///
    /// This is used by the async runtime persistence worker so transcript
    /// durability does not require a blocking worker task.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn append_many_async(&self, entries: &[TranscriptEntry]) -> Result<usize> {
        let store = self.clone();
        let entries = entries.to_vec();
        tokio::task::spawn_blocking(move || store.append_many(&entries))
            .await
            .map_err(|error| {
                TranscriptStoreError::invalid_state(format!(
                    "transcript persistence worker join failed: {error}"
                ))
            })?
    }

    /// Appends one validated presentation entry to its conversation file.
    ///
    /// Presentation rows are user-interface replay state. They intentionally
    /// live beside, not inside, model-facing transcript history. A new explicit
    /// sequence must advance the destination frontier; fork copies use the
    /// already-locked writer to preserve historical row order and numbering.
    pub fn append_presentation(&self, entry: &AgentPresentationEntry) -> Result<()> {
        let _conversation_lock = self.acquire_conversation_lock(&entry.conversation_id)?;
        self.check_public_presentation_append_locked(&entry.conversation_id)?;
        self.append_presentation_locked(entry, true)
    }

    /// An unfinished active deletion (including fork compensation) still owns
    /// this destination. Only the fork's already-locked private writer may
    /// populate a provisional target behind that rollback journal.
    fn check_public_presentation_append_locked(&self, conversation_id: &str) -> Result<()> {
        if self.active_delete_pending(conversation_id)? {
            return Err(TranscriptStoreError::conflict(
                "presentation append refused while active deletion is pending",
            ));
        }
        self.require_no_pending_presentation_append_locked(conversation_id)
    }

    /// Refuses to supersede original append custody while holding the
    /// conversation lease. Only a missing record permits ordinary operations;
    /// unreadable or invalid records still need their own disposition.
    pub(super) fn require_no_pending_presentation_append_locked(
        &self,
        conversation_id: &str,
    ) -> Result<()> {
        let path = self
            .session_dir_for(conversation_id)?
            .join("presentation-append.pending");
        match std_fs::symlink_metadata(path) {
            Ok(_) => Err(TranscriptStoreError::conflict(
                "ordinary presentation append is unsettled",
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Uses the ordinary presentation append path under existing ownership.
    /// Fork capture holds the target lock through epoch and metadata publication.
    fn append_presentation_locked(
        &self,
        entry: &AgentPresentationEntry,
        require_advance: bool,
    ) -> Result<()> {
        let entry = entry.normalized_for_agent_log_wrap();
        entry.validate()?;
        if entry.source_content_type.as_deref() == Some(super::steering::CONTENT_TYPE) {
            return self.append_presentation_many_locked(&[entry]).map(|_| ());
        }
        self.ensure_session_dir(&entry.conversation_id)?;
        // Finish or discard any inherited publication before new tail bytes are
        // accepted, so pending evidence never describes a mutated tail.
        self.recover_presentation_compaction(&entry.conversation_id)?;
        let frontier = self.latest_presentation_sequence_locked(&entry.conversation_id)?;
        if require_advance && entry.sequence <= frontier {
            return Err(TranscriptStoreError::invalid_state(
                "explicit presentation sequence does not advance the log",
            ));
        }
        let latest_sequence = frontier.max(entry.sequence);
        let path = self.presentation_path_for(&entry.conversation_id)?;
        let encoded = entry.encode()?;
        self.retire_active_delete_before_presentation(&entry.conversation_id)?;
        let mut file = Self::open_presentation_tail_for_append(&path)?;
        let mut framed = encoded.as_bytes().to_vec();
        framed.push(b'\n');
        let publication =
            self.record_nonordinary_transfer(&entry.conversation_id, &file, frontier, &framed)?;
        file.write_all(encoded.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        self.write_presentation_index(&entry.conversation_id, latest_sequence)?;
        if let Some(publication) = publication {
            self.upsert_catalog_after_presentation(&entry)?;
            publication.commit_head(&file, latest_sequence)?;
            publication.retire()?;
            return self.compact_presentation_tail_if_needed(
                &entry.conversation_id,
                &path,
                &mut file,
            );
        }
        self.compact_presentation_tail_if_needed(&entry.conversation_id, &path, &mut file)?;
        self.upsert_catalog_after_presentation(&entry)?;
        Ok(())
    }

    /// Under the conversation lock, check the row boundary on the same file
    /// descriptor that will receive the append. A sequence index cannot prove
    /// framing, and a torn suffix cannot be completed without exact evidence.
    fn open_presentation_tail_for_append(path: &Path) -> Result<std_fs::File> {
        let file = Self::open_checked_presentation_tail(
            path,
            OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .mode(0o600),
        )?;
        if let Some(last_offset) = file.metadata()?.len().checked_sub(1) {
            let mut last = [0];
            file.read_exact_at(&mut last, last_offset)?;
            if last[0] != b'\n' {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation tail has an unterminated row; append refused",
                ));
            }
        }
        file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }

    /// Rejects aliased and special cleartext files before reading or writing
    /// rows. The conversation lease orders cooperating writers; it does not
    /// pin the parent namespace or prevent later external replacement.
    fn open_checked_presentation_tail(
        path: &Path,
        options: &mut OpenOptions,
    ) -> Result<std_fs::File> {
        let file = options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(TranscriptStoreError::conflict(
                "presentation tail requires a regular file with exactly one link",
            ));
        }
        Ok(file)
    }

    /// Reads the same checked kind of cleartext tail the append lanes accept.
    /// Absence is distinct from an existing empty file or a dangling link.
    fn read_checked_presentation_tail(path: &Path) -> Result<Option<Vec<u8>>> {
        let mut tail = Vec::new();
        match Self::open_checked_presentation_tail(path, OpenOptions::new().read(true)) {
            Ok(mut file) => file.read_to_end(&mut tail)?,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(tail))
    }

    /// Checks only the final delimiter of an ordinary cleartext tail. A
    /// negative result does not qualify replay, acknowledge an append, or
    /// authorize repair. Compaction recovery remains with the replay reader.
    pub fn startup_has_unterminated_presentation_tail(
        &self,
        conversation_id: &str,
    ) -> Result<bool> {
        let path = self.presentation_path_for(conversation_id)?;
        let _lease = self.acquire_conversation_lock_without_recovery(conversation_id)?;
        for artifact in [
            self.presentation_compaction_witness_path_for(conversation_id)?,
            self.presentation_retiring_path_for(conversation_id)?,
        ] {
            match std_fs::symlink_metadata(artifact) {
                Ok(_) => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let file = match Self::open_checked_presentation_tail(&path, OpenOptions::new().read(true))
        {
            Ok(file) => file,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let Some(last_offset) = file.metadata()?.len().checked_sub(1) else {
            return Ok(false);
        };
        let mut last = [0];
        file.read_exact_at(&mut last, last_offset)?;
        Self::check_selected_presentation_tail(&path, &file)?;
        if file.metadata()?.len() != last_offset + 1 {
            return Err(TranscriptStoreError::conflict(
                "presentation tail length changed",
            ));
        }
        Ok(last[0] != b'\n')
    }

    /// Assigns contiguous sequences and appends one immutable presentation batch.
    ///
    /// The existing per-conversation lock covers sequence discovery, one file
    /// append and sync, one index update, at most one compaction, and one catalog
    /// update. This keeps actor-enqueued presentation effects ordered with
    /// transcript and archive effects while removing filesystem work from the
    /// serialized runtime owner.
    pub fn append_presentation_many(&self, entries: &[AgentPresentationEntry]) -> Result<usize> {
        self.append_presentation_many_observed(entries)
            .map_err(PresentationAppendFailure::into_error)
    }

    /// Appends a batch and classifies failures relative to its first row write.
    /// Recovery of an earlier compaction may occur even if this batch is unissued.
    pub fn append_presentation_many_observed(
        &self,
        entries: &[AgentPresentationEntry],
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        if self.records_presentation_batch(entries) {
            // Capture before rename, including the direct lane. Failure of a
            // later directory sync must not be mistaken for non-publication.
            let mut writer = self.clone();
            let receipt = writer.presentation_attempt.get_or_insert_default().clone();
            return writer
                .append_recorded_presentation_many_observed(entries)
                .map_err(|failure| match (failure, receipt.pending()) {
                    (PresentationAppendFailure::NotIssued(error), Some(record)) => {
                        PresentationAppendFailure::Uncertain {
                            assigned: None,
                            placement: None,
                            pending_index: None,
                            pending_record: Some(record),
                            error,
                        }
                    }
                    (PresentationAppendFailure::NotIssued(error), None) => {
                        receipt.unpublished(error)
                    }
                    (failure, _) => failure,
                });
        }
        let Some(first) = entries.first() else {
            return Ok(0);
        };
        let _conversation_lock = self.acquire_conversation_lock(&first.conversation_id)?;
        self.check_public_presentation_append_locked(&first.conversation_id)?;
        self.append_presentation_many_locked_observed(entries, None)
    }

    /// Appends an ordinary batch with an on-disk record of its exact assigned
    /// bytes before issuing any rows. An error does not authorize resubmission:
    /// a published record can remain even if no row was issued by this call.
    /// An earlier, settled tail may be compacted before publishing this batch;
    /// neither append settlement nor live recovery compacts the new rows.
    pub fn append_recorded_presentation_many_observed(
        &self,
        entries: &[AgentPresentationEntry],
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        self.append_recorded_presentation_many_with_tail_bound(
            entries,
            presentation_append::MAX_BATCH_BYTES as u64,
        )
    }

    fn append_recorded_presentation_many_with_tail_bound(
        &self,
        entries: &[AgentPresentationEntry],
        tail_bound: u64,
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        let Some(first) = entries.first() else {
            return Ok(0);
        };
        self.check_presentation_root()?;
        let _conversation_lock = self.acquire_conversation_lock(&first.conversation_id)?;
        self.check_presentation_root()?;
        if let Some(attempt) = &self.presentation_attempt {
            attempt.bind(self, entries)?;
            if attempt.is_parked() {
                return Err(TranscriptStoreError::conflict(
                    "earlier presentation write is unsettled",
                )
                .into());
            }
        }
        self.check_public_presentation_append_locked(&first.conversation_id)?;
        self.append_presentation_many_locked_observed(entries, Some(tail_bound))
    }

    /// Assigns and persists a batch while its conversation lock is already held.
    fn append_presentation_many_locked(&self, entries: &[AgentPresentationEntry]) -> Result<usize> {
        self.append_presentation_many_locked_observed(entries, None)
            .map_err(PresentationAppendFailure::into_error)
    }

    fn append_presentation_many_locked_observed(
        &self,
        entries: &[AgentPresentationEntry],
        recorded_tail_bound: Option<u64>,
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        let Some(first) = entries.first() else {
            return Ok(0);
        };
        let recorded = recorded_tail_bound.is_some();
        validate_conversation_id(&first.conversation_id).map_err(TranscriptStoreError::from)?;
        let ordinary = entries.iter().all(Self::ordinary_index_settlement_row);
        if recorded && (!ordinary || entries.len() > presentation_append::MAX_ROWS) {
            return Err(TranscriptStoreError::invalid_args(
                "recorded presentation append requires a bounded ordinary batch",
            )
            .into());
        }
        // Recorded admission must not enter the legacy compaction recovery
        // reader, which can decode unbounded history. A competing publication
        // stays with its existing owner.
        if recorded {
            self.check_recorded_presentation_owners(&first.conversation_id)?;
        } else {
            self.recover_presentation_compaction(&first.conversation_id)?;
        }
        if entries
            .iter()
            .any(|entry| entry.conversation_id != first.conversation_id)
        {
            return Err(TranscriptStoreError::invalid_args(
                "presentation batch entries must share one conversation",
            )
            .into());
        }
        let mut steering_sources = BTreeMap::new();
        if entries.iter().any(|entry| {
            entry.source_content_type.as_deref() == Some(super::steering::CONTENT_TYPE)
        }) {
            for entry in self.inspect_presentation_unlocked(&first.conversation_id)? {
                if entry.source_content_type.as_deref() == Some(super::steering::CONTENT_TYPE) {
                    let source = super::steering::Source::decode(
                        entry.source_text.as_deref().unwrap_or_default(),
                    )?;
                    if let Some(previous) = steering_sources.insert(
                        source.receipt.id.clone(),
                        (source.clone(), entry.presentation.clone()),
                    ) && previous != (source, entry.presentation)
                    {
                        return Err(TranscriptStoreError::invalid_state(
                            "conflicting durable steering occurrence",
                        )
                        .into());
                    }
                }
            }
        }
        let path = self.presentation_path_for(&first.conversation_id)?;
        // Reuse the allocator's scan. The pinned read descriptor (if any)
        // keeps this observation tied to the inode opened for append below.
        let (frontier, prefix) = if let Some(tail_bound) = recorded_tail_bound {
            let prefix = Self::observe_recorded_presentation_prefix(
                &path,
                &first.conversation_id,
                tail_bound,
            )?;
            let indexed = self.read_bounded_presentation_index(&first.conversation_id)?;
            let frontier = prefix
                .sequence
                .max(indexed.map_or(0, |(sequence, _)| sequence));
            (frontier, Some(prefix))
        } else if ordinary {
            let prefix = Self::observe_presentation_prefix(&path, &first.conversation_id)?;
            let frontier =
                self.presentation_sequence_with_tail(&first.conversation_id, prefix.sequence)?;
            (frontier, Some(prefix))
        } else {
            (
                self.latest_presentation_sequence_locked(&first.conversation_id)?,
                None,
            )
        };
        let mut sequence = Some(Self::presentation_sequence_successor(frontier)?);
        let mut normalized = Vec::with_capacity(entries.len());
        let mut encoded = String::new();
        for entry in entries {
            let mut entry = if recorded {
                entry.normalize_recorded_append(presentation_append::MAX_ENCODED_ROW_BYTES)?
            } else {
                entry.normalized_for_agent_log_wrap()
            };
            entry.sequence = sequence.ok_or_else(|| {
                TranscriptStoreError::invalid_state("presentation sequence exhausted")
            })?;
            entry.validate()?;
            if entry.source_content_type.as_deref() == Some(super::steering::CONTENT_TYPE) {
                let source = super::steering::Source::decode(
                    entry.source_text.as_deref().unwrap_or_default(),
                )?;
                if let Some(previous) = steering_sources.get(&source.receipt.id) {
                    if previous.0 != source
                        || (previous.1.is_some()
                            && entry.presentation.is_some()
                            && previous.1 != entry.presentation)
                    {
                        return Err(TranscriptStoreError::invalid_state(
                            "conflicting steering occurrence retry",
                        )
                        .into());
                    }
                    continue;
                }
                steering_sources.insert(
                    source.receipt.id.clone(),
                    (source, entry.presentation.clone()),
                );
            }
            let row = entry.encode()?;
            if let Some(tail_bound) = recorded_tail_bound
                && (row.len() > presentation_append::MAX_ENCODED_ROW_BYTES
                    || (encoded.len().saturating_add(row.len()).saturating_add(1) as u64)
                        > tail_bound)
            {
                return Err(TranscriptStoreError::invalid_args(
                    "recorded presentation append exceeds the encoded batch bounds",
                )
                .into());
            }
            encoded.push_str(&row);
            encoded.push('\n');
            sequence = entry.sequence.checked_add(1);
            normalized.push(entry);
        }
        let (Some(first_normalized), Some(latest)) = (normalized.first(), normalized.last()) else {
            return Ok(0);
        };
        let assigned = first_normalized.sequence..=latest.sequence;
        self.retire_active_delete_before_presentation(&first.conversation_id)?;
        self.ensure_session_dir(&first.conversation_id)?;
        let mut file = Self::open_presentation_tail_for_append(&path)?;
        let prefix_digest = if let Some(prefix) = prefix {
            let selected = file.metadata().map_err(TranscriptStoreError::from)?;
            let same_tail = match &prefix.tail {
                Some(file) => {
                    let observed = file.metadata().map_err(TranscriptStoreError::from)?;
                    selected.dev() == observed.dev() && selected.ino() == observed.ino()
                }
                None => true,
            };
            if !same_tail || selected.len() != prefix.length {
                return Err(TranscriptStoreError::conflict(
                    "presentation tail changed between sequence allocation and append",
                )
                .into());
            }
            if recorded {
                let cid = &first.conversation_id;
                if self
                    .presentation_compressed_path_for(cid)?
                    .try_exists()
                    .map_err(TranscriptStoreError::from)?
                    && self.read_bounded_presentation_index(cid)? != Some((frontier, true))
                {
                    return Err(TranscriptStoreError::conflict("recorded append requires a qualified index at the compressed history frontier").into());
                }
                PresentationHead::adopt(
                    &self.session_dir_for(cid)?,
                    cid,
                    &file,
                    &prefix,
                    frontier,
                    None,
                )?;
                if let Some(attempt) = &self.presentation_attempt {
                    attempt.bind_if_needed(self, entries)?;
                }
            }
            if let Some(tail_bound) = recorded_tail_bound
                && (prefix.length >= self.presentation_compaction_threshold
                    || prefix.length.saturating_add(encoded.len() as u64) > tail_bound)
            {
                if self.read_bounded_presentation_index(&first.conversation_id)?
                    != Some((frontier, true))
                {
                    return Err(TranscriptStoreError::conflict(
                        "recorded tail reclamation requires a qualified index at the frontier",
                    )
                    .into());
                }
                // Persist absence of the old append record before retiring any
                // bytes it could still describe after a crash.
                self.sync_presentation_session_dir(&first.conversation_id)?;
                self.compact_presentation_tail(
                    &first.conversation_id,
                    &path,
                    &mut file,
                    Some(&prefix),
                )?;
                Some(Sha256::digest([]).into())
            } else {
                Some(prefix.digest)
            }
        } else {
            None
        };
        let original = file.metadata().map_err(TranscriptStoreError::from)?;
        let publication = if recorded {
            let digest = prefix_digest.ok_or_else(|| {
                TranscriptStoreError::invalid_state("recorded append has no prefix observation")
            })?;
            let publication = self.publish_presentation_append_record(
                &first.conversation_id,
                &file,
                original.len(),
                digest,
                frontier,
                encoded.as_bytes(),
                2,
            )?;
            Self::check_selected_presentation_tail(&path, &file)?;
            Some(publication)
        } else {
            self.record_nonordinary_transfer(
                &first.conversation_id,
                &file,
                frontier,
                encoded.as_bytes(),
            )?
        };
        let mut index_failed = false;
        (|| -> Result<usize> {
            #[cfg(test)]
            if normalized.len() > 1
                && self
                    .stop_presentation_batch_after_first_row
                    .swap(false, Ordering::SeqCst)
            {
                let first_end = encoded.find('\n').expect("encoded row has a delimiter");
                file.write_all(&encoded.as_bytes()[..=first_end])?;
                file.sync_all()?;
                return Err(
                    std::io::Error::other("injected framed partial presentation batch").into(),
                );
            }
            #[cfg(any(test, feature = "test-support"))]
            if self
                .tear_next_presentation_batch
                .swap(false, Ordering::SeqCst)
            {
                let bytes = encoded.as_bytes();
                let prefix_len = bytes
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(1, |first_end| (first_end + 2).min(bytes.len() - 1));
                file.write_all(&bytes[..prefix_len])?;
                return Err(std::io::Error::other("injected torn presentation batch").into());
            }
            file.write_all(encoded.as_bytes())?;
            file.sync_all()?;
            if let Err(error) =
                self.write_presentation_index(&latest.conversation_id, latest.sequence)
            {
                index_failed = true;
                return Err(error);
            }
            if let Some(publication) = &publication {
                self.upsert_catalog_after_presentation(latest)?;
                Self::check_selected_presentation_tail(&path, &file)?;
                publication.commit_head(&file, latest.sequence)?;
                publication.retire()?;
                if !recorded {
                    self.compact_presentation_tail_if_needed(
                        &first.conversation_id,
                        &path,
                        &mut file,
                    )?;
                }
            } else {
                self.compact_presentation_tail_if_needed(&first.conversation_id, &path, &mut file)?;
                self.upsert_catalog_after_presentation(latest)?;
            }
            Ok(encoded.len())
        })()
        .map_err(|error| {
            let placement = PresentationAppendPlacement {
                device: original.dev(),
                inode: original.ino(),
                tail_offset: original.len(),
                encoded_bytes: encoded.len(),
                encoded_sha256: Sha256::digest(encoded.as_bytes()).into(),
            };
            let (pending_record, pending_index) = if let Some(publication) = publication {
                (
                    Some(
                        self.presentation_attempt
                            .as_ref()
                            .and_then(PresentationAttempt::pending)
                            .unwrap_or_else(|| PendingRecordedPresentation::new(publication, file)),
                    ),
                    None,
                )
            } else {
                let pending_index = prefix_digest.filter(|_| index_failed).map(|prefix_digest| {
                    PendingPresentationIndex(Arc::new(PendingPresentationIndexInner {
                        path,
                        assigned: assigned.clone(),
                        placement,
                        prefix_digest,
                        tail: file,
                    }))
                });
                (None, pending_index)
            };
            PresentationAppendFailure::Uncertain {
                assigned: Some(assigned),
                placement: Some(Box::new(placement)),
                pending_index,
                pending_record,
                error,
            }
        })
    }

    /// Appends a presentation batch on Tokio's blocking pool.
    pub async fn append_presentation_many_async(
        &self,
        entries: &[AgentPresentationEntry],
    ) -> Result<usize> {
        self.append_presentation_many_observed_async(entries)
            .await
            .map_err(PresentationAppendFailure::into_error)
    }

    /// Preserves the first-row write boundary across the blocking worker join.
    pub async fn append_presentation_many_observed_async(
        &self,
        entries: &[AgentPresentationEntry],
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        self.append_presentation_many_guarded_async(entries, None)
            .await
    }

    /// Holds the caller's physical witness until the blocking append returns.
    pub async fn append_presentation_many_guarded_async(
        &self,
        entries: &[AgentPresentationEntry],
        physical: Option<Arc<()>>,
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        self.append_presentation_with_return(
            entries,
            physical,
            PresentationAttempt::default(),
            |_| {},
        )
        .await
    }

    /// Publish the original blocking result before releasing physical custody,
    /// even when the async waiter or its event delivery has been cancelled.
    pub async fn append_presentation_with_return(
        &self,
        entries: &[AgentPresentationEntry],
        physical: Option<Arc<()>>,
        attempt: PresentationAttempt,
        returned: impl FnOnce(&std::result::Result<usize, PresentationAppendFailure>) + Send + 'static,
    ) -> std::result::Result<usize, PresentationAppendFailure> {
        let mut store = self.clone();
        if store.records_presentation_batch(entries) {
            store.presentation_attempt = Some(attempt.clone());
        }
        let entries = entries.to_vec();
        tokio::task::spawn_blocking(move || {
            let _physical = physical;
            let result = store.append_presentation_many_observed(&entries);
            #[cfg(any(test, feature = "test-support"))]
            let panic_after_write = result.is_ok()
                && store
                    .panic_after_presentation_append
                    .swap(false, Ordering::SeqCst);
            #[cfg(any(test, feature = "test-support"))]
            if panic_after_write {
                panic!("injected presentation worker panic after successful append");
            }
            returned(&result);
            result
        })
        .await
        .map_err(|error| PresentationAppendFailure::Uncertain {
            assigned: None,
            placement: None,
            pending_index: None,
            pending_record: attempt.pending(),
            error: TranscriptStoreError::invalid_state(format!(
                "presentation persistence worker join failed: {error}"
            )),
        })?
    }

    /// Observes whether the checked cleartext tail ends with the complete batch
    /// recorded by `placement`. The conversation lease excludes cooperating
    /// writers for this check only. A match is not a durability receipt, does
    /// not validate earlier rows or compressed history, and authorizes no repair.
    /// Missing, moved, shortened, extended, or different bytes do not match.
    pub fn observes_presentation_append_suffix(
        &self,
        conversation_id: &str,
        placement: &PresentationAppendPlacement,
    ) -> Result<bool> {
        let path = self.presentation_path_for(conversation_id)?;
        if Self::presentation_append_suffix_end(placement).is_none() {
            return Ok(false);
        }
        let _lease = self.acquire_conversation_lock_without_recovery(conversation_id)?;
        Ok(Self::open_matching_presentation_suffix(&path, placement, false)?.is_some())
    }

    fn presentation_append_suffix_end(placement: &PresentationAppendPlacement) -> Option<u64> {
        let length = u64::try_from(placement.encoded_bytes).ok()?;
        (length != 0).then_some(())?;
        placement.tail_offset.checked_add(length)
    }

    /// Caller holds the conversation lease; a match returns that same descriptor.
    fn open_matching_presentation_suffix(
        path: &Path,
        placement: &PresentationAppendPlacement,
        writable: bool,
    ) -> Result<Option<(std_fs::File, u64)>> {
        let Some(end) = Self::presentation_append_suffix_end(placement) else {
            return Ok(None);
        };
        let mut file = match Self::open_checked_presentation_tail(
            path,
            OpenOptions::new().read(true).write(writable),
        ) {
            Ok(file) => file,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let original = file.metadata()?;
        if (original.dev(), original.ino(), original.len())
            != (placement.device, placement.inode, end)
        {
            return Ok(None);
        }
        let mut delimiter = [0];
        if let Some(previous) = placement.tail_offset.checked_sub(1) {
            file.read_exact_at(&mut delimiter, previous)?;
            if delimiter[0] != b'\n' {
                return Ok(None);
            }
        }
        file.read_exact_at(&mut delimiter, end - 1)?;
        if delimiter[0] != b'\n' {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(placement.tail_offset))?;
        let mut suffix = (&mut file).take(end - placement.tail_offset);
        let mut digest = Sha256::new();
        let mut buffer = [0; 8192];
        loop {
            let count = suffix.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
        if suffix.limit() != 0 || <[u8; 32]>::from(digest.finalize()) != placement.encoded_sha256 {
            return Ok(None);
        }
        Self::check_selected_presentation_tail(path, &file)?;
        Ok((file.metadata()?.len() == end).then_some((file, end)))
    }

    fn ordinary_index_settlement_row(entry: &AgentPresentationEntry) -> bool {
        // Conservatively exclude all peer echo rows, including sent echoes.
        !entry
            .source_content_type
            .as_deref()
            .is_some_and(|content_type| {
                content_type == super::steering::CONTENT_TYPE
                    || content_type == super::PEER_PRESENTATION_CONTENT_TYPE
            })
    }

    /// Publishes the index and catalog for the original retained ordinary batch
    /// without appending or compacting. Success is specific to this batch; it
    /// does not acknowledge unrelated transcript or presentation history.
    ///
    /// `Ok(false)` refuses mismatched evidence or another lifecycle owner.
    /// An I/O error may follow partial metadata publication; neither result
    /// authorizes re-appending or dropping the retained source. This checkpoint
    /// handles only active cleartext histories, not compressed history recovery.
    pub fn settle_presentation_index(
        &self,
        pending: &PendingPresentationIndex,
        entries: &[AgentPresentationEntry],
    ) -> Result<bool> {
        let pending = &pending.0;
        let Some(first) = entries.first() else {
            return Ok(false);
        };
        let cid = &first.conversation_id;
        let path = self.presentation_path_for(cid)?;
        let mut range = pending.assigned.clone();
        if path != pending.path || range.size_hint() != (entries.len(), Some(entries.len())) {
            return Ok(false);
        }
        let mut digest = Sha256::new();
        let mut bytes = 0usize;
        let mut latest = None;
        for (entry, sequence) in entries.iter().zip(&mut range) {
            if &entry.conversation_id != cid || !Self::ordinary_index_settlement_row(entry) {
                return Ok(false);
            }
            let mut entry = entry.normalized_for_agent_log_wrap();
            entry.sequence = sequence;
            let encoded = entry.encode()?;
            let Some(next) = bytes
                .checked_add(encoded.len())
                .and_then(|n| n.checked_add(1))
            else {
                return Ok(false);
            };
            bytes = next;
            digest.update(encoded.as_bytes());
            digest.update(b"\n");
            latest = Some(entry);
        }
        let Some(latest) = latest else {
            return Ok(false);
        };
        if bytes != pending.placement.encoded_bytes
            || <[u8; 32]>::from(digest.finalize()) != pending.placement.encoded_sha256
        {
            return Ok(false);
        }

        let _lease = self.acquire_conversation_lock_without_recovery(cid)?;
        self.require_no_pending_presentation_append_locked(cid)?;
        if self.fork_target_recovery_artifacts_exist(cid)? {
            return Ok(false);
        }
        for artifact in [
            self.presentation_compressed_path_for(cid)?,
            self.presentation_compaction_witness_path_for(cid)?,
            self.presentation_retiring_path_for(cid)?,
        ] {
            match std_fs::symlink_metadata(artifact) {
                Ok(_) => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let Some((mut file, end)) =
            Self::open_matching_presentation_suffix(&path, &pending.placement, true)?
        else {
            return Ok(false);
        };
        // The match above uses placement sampled from this still-live
        // descriptor. Recheck selection explicitly, including its link count.
        Self::check_selected_presentation_tail(&path, &pending.tail)?;
        file.seek(SeekFrom::Start(0))?;
        let mut prefix = BufReader::new((&mut file).take(pending.placement.tail_offset));
        let mut digest = Sha256::new();
        let prefix_sequence =
            Self::read_presentation_tail_frontier(&mut prefix, cid, Some(&mut digest))?;
        if prefix.get_ref().limit() != 0
            || <[u8; 32]>::from(digest.finalize()) != pending.prefix_digest
            || prefix_sequence >= *pending.assigned.start()
            || self
                .read_presentation_index(cid)?
                .is_some_and(|(sequence, _)| sequence > latest.sequence)
        {
            return Ok(false);
        }
        let existing = catalog::record_for_mutation(self, cid)?;
        if existing
            .as_ref()
            .is_some_and(|record| record.session.archived_at_unix_seconds.is_some())
        {
            return Ok(false);
        }
        file.sync_all()?;
        Self::check_selected_presentation_tail(&path, &file)?;
        if file.metadata()?.len() != end {
            return Ok(false);
        }
        self.write_presentation_index(cid, latest.sequence)?;
        self.publish_presentation_catalog(&latest, existing)?;
        Self::check_selected_presentation_tail(&path, &file)?;
        Ok(file.metadata()?.len() == end)
    }

    /// Updates one catalog row after a presentation append without replaying history.
    fn upsert_catalog_after_presentation(&self, entry: &AgentPresentationEntry) -> Result<()> {
        if self.active_delete_pending(&entry.conversation_id)? {
            return Ok(());
        }
        let existing = catalog::record_for_mutation(self, &entry.conversation_id)?;
        self.publish_presentation_catalog(entry, existing)
    }

    fn publish_presentation_catalog(
        &self,
        entry: &AgentPresentationEntry,
        existing: Option<catalog::CatalogRecord>,
    ) -> Result<()> {
        let named = if existing.is_none() {
            self.read_named_sessions_index()?
                .remove(&entry.conversation_id)
        } else {
            None
        };
        let summary = if let Some(summary) = self.summary(&entry.conversation_id)? {
            summary
        } else if let Some(record) = existing.as_ref() {
            let mut summary = record.session.summary.clone();
            if summary.first_created_at_unix_seconds == 0 {
                summary.first_created_at_unix_seconds = entry.created_at_unix_seconds;
            }
            summary.last_created_at_unix_seconds = entry.created_at_unix_seconds;
            summary.last_turn_id = entry.turn_id.clone().unwrap_or_default();
            summary.pane_id = entry.pane_id.clone();
            summary
        } else {
            ConversationSummary {
                conversation_id: entry.conversation_id.clone(),
                entries: 0,
                first_created_at_unix_seconds: entry.created_at_unix_seconds,
                last_created_at_unix_seconds: entry.created_at_unix_seconds,
                last_turn_id: entry.turn_id.clone().unwrap_or_default(),
                agent_id: String::new(),
                pane_id: entry.pane_id.clone(),
                directory: named.as_ref().and_then(|session| session.directory.clone()),
                project_root: None,
                initial_prompt: None,
                latest_user_prompt: None,
            }
        };
        let candidate = CatalogCandidate {
            summary,
            name: named
                .as_ref()
                .map(|session| session.name.clone())
                .or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|record| record.session.name.clone())
                }),
            named_at_unix_seconds: named.as_ref().map(|session| session.named_at_unix_seconds),
            name_preferred: named
                .as_ref()
                .map(|session| !session.ephemeral)
                .unwrap_or(true),
            conversation_kind: self.conversation_kind(&entry.conversation_id)?,
            has_transcript: self.transcript_path_for(&entry.conversation_id)?.is_file()
                || self
                    .legacy_transcript_path_for(&entry.conversation_id)?
                    .is_file(),
            has_presentation: true,
            payload_layout: CatalogPayloadLayout::Directory,
            archived_at_unix_seconds: None,
            archive_compressed_bytes: None,
            archive_sha256: None,
        };
        catalog::upsert(self, &candidate, entry.created_at_unix_seconds)
    }

    /// Acquires the presentation mutation lock and returns a coherent snapshot.
    ///
    /// The returned lock remains held until its owner drops it. Direct resume
    /// workers retain it through actor installation so another process cannot
    /// append a durable presentation row between projection and commit.
    pub fn lock_presentation_snapshot(
        &self,
        conversation_id: &str,
    ) -> Result<(std::fs::File, Vec<AgentPresentationEntry>, u64)> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(barrier) = self
            .presentation_lock_barrier
            .lock()
            .map_err(|_| TranscriptStoreError::invalid_state("presentation test barrier poisoned"))?
            .take()
        {
            barrier.observed.send(()).map_err(|_| {
                TranscriptStoreError::invalid_state("presentation test observer disconnected")
            })?;
            barrier
                .resume
                .recv_timeout(std::time::Duration::from_secs(10))
                .map_err(|error| {
                    TranscriptStoreError::invalid_state(format!(
                        "presentation lock test barrier failed: {error}"
                    ))
                })?;
        }
        let lock = self.acquire_conversation_lock(conversation_id)?;
        self.check_presentation_reconstruction_locked(conversation_id)?;
        self.prepare_legacy_presentation_locked(conversation_id)?;
        let entries = self.inspect_presentation_unlocked(conversation_id)?;
        let sequence = self
            .read_presentation_index(conversation_id)?
            .map(|(sequence, _qualified)| sequence)
            .unwrap_or_default()
            .max(
                entries
                    .iter()
                    .map(|entry| entry.sequence)
                    .max()
                    .unwrap_or_default(),
            );
        Ok((lock, entries, sequence))
    }

    /// Installs a single owned-fixture pre-lock handshake for causal resume tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn gate_next_presentation_lock_for_tests(
        &self,
        observed: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self.presentation_lock_barrier.lock().unwrap() =
            Some(super::types::ArchiveRecoveryReadBarrier { observed, resume });
    }

    /// Reads all presentation entries for one conversation.
    ///
    /// Missing presentation logs are treated as empty so older transcript
    /// directories can still use synthesized resume display.
    pub fn inspect_presentation(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<AgentPresentationEntry>> {
        self.inspect_presentation_unlocked(conversation_id)
    }

    /// Takes a coherent read for resize reconstruction without running recovery.
    /// This qualifies the source at read time, not a later screen installation.
    pub fn inspect_presentation_for_resize(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<AgentPresentationEntry>> {
        let _lock = self.acquire_conversation_lock_without_recovery(conversation_id)?;
        self.check_presentation_reconstruction_locked(conversation_id)?;
        self.inspect_presentation_unlocked(conversation_id)
    }

    /// Checks a repaired presentation source without migrating or clearing it.
    pub(super) fn check_revalidation_presentation_locked(
        &self,
        conversation_id: &str,
    ) -> Result<()> {
        self.check_presentation_reconstruction_locked(conversation_id)?;
        self.check_presentation_head_tail(conversation_id)?;
        self.inspect_presentation_unlocked(conversation_id)
            .map(drop)
    }

    fn check_presentation_reconstruction_locked(&self, conversation_id: &str) -> Result<()> {
        if self.active_delete_pending(conversation_id)? {
            return Err(TranscriptStoreError::conflict(
                "presentation snapshot refused while active deletion is pending",
            ));
        }
        self.require_no_pending_presentation_append_locked(conversation_id)
    }

    /// Reads presentation rows while the caller owns any required lock.
    fn inspect_presentation_unlocked(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<AgentPresentationEntry>> {
        let mut data = String::new();
        let compressed_path = self.presentation_compressed_path_for(conversation_id)?;
        let witness = self.read_presentation_compaction_witness(conversation_id)?;
        let mut sealed = Vec::new();
        if PresentationHead::visit(
            &self.session_dir_for(conversation_id)?,
            conversation_id,
            witness.as_ref(),
            |row| sealed.push(row),
        )? {
            return Ok(sealed);
        }
        let mut compressed_len = 0u64;
        if compressed_path.exists() {
            let compressed = std_fs::read(&compressed_path)?;
            compressed_len = u64::try_from(compressed.len()).map_err(|_| {
                TranscriptStoreError::invalid_state("presentation history length overflow")
            })?;
            // Publication evidence speaks only for its own frame range. When it
            // accounts for the whole file it is authoritative; when the file is
            // shorter, the recorded frame was never committed and the intact tail
            // stays authoritative; anything else is unaccounted, and unaccounted
            // bytes are decoded strictly rather than hidden.
            let committed_len =
                self.committed_presentation_history_len(compressed_len, witness.as_ref())?;
            let decoded =
                zstd::stream::decode_all(&compressed[..committed_len]).map_err(|error| {
                    TranscriptStoreError::invalid_args(format!(
                        "presentation compressed history decode failed: {error}"
                    ))
                })?;
            data.push_str(&String::from_utf8(decoded).map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "presentation compressed history is not UTF-8: {error}"
                ))
            })?);
        }
        let path = self.presentation_path_for(conversation_id)?;
        if let Some(tail) = Self::read_checked_presentation_tail(&path)? {
            // A committed frame whose source tail was never truncated is the same
            // source twice. Retire exactly the proven consumed prefix and keep any
            // rows appended after the interruption.
            let exact_publication = witness
                .as_ref()
                .is_some_and(|witness| witness.frame_end() == Some(compressed_len));
            // Retiring the cleartext prefix is only honest when the recorded
            // frame actually decodes to the recorded source; a same-length but
            // altered frame must fail rather than present the wrong history.
            let retired = match witness.as_ref() {
                Some(witness) if exact_publication => {
                    let compressed = std_fs::read(&compressed_path)?;
                    if Self::presentation_compaction_frame_source(&compressed, witness).is_none() {
                        return Err(TranscriptStoreError::invalid_state(
                            "presentation compressed history frame does not match its published evidence",
                        ));
                    }
                    witness.verified_source_prefix(&tail).unwrap_or(0)
                }
                _ => 0,
            };
            let tail = &tail[retired..];
            if !tail.is_empty() && !tail.ends_with(b"\n") {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation tail has an unterminated row",
                ));
            }
            data.push_str(std::str::from_utf8(tail).map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "presentation cleartext tail is not UTF-8: {error}"
                ))
            })?);
        }
        if data.is_empty() {
            return Ok(Vec::new());
        }
        data.lines()
            .filter(|line| !line.trim().is_empty())
            .map(AgentPresentationEntry::decode)
            .collect()
    }

    /// Observes the sequence frontier, including complete rows that outlived
    /// an index update. The observation is neither a reservation nor a durable
    /// acknowledgement of any write.
    pub fn latest_presentation_sequence(&self, conversation_id: &str) -> Result<u64> {
        let _lock = self.acquire_conversation_lock_without_recovery(conversation_id)?;
        self.check_presentation_reconstruction_locked(conversation_id)?;
        self.latest_presentation_sequence_locked(conversation_id)
    }

    fn latest_presentation_sequence_locked(&self, conversation_id: &str) -> Result<u64> {
        self.check_presentation_head_tail(conversation_id)?;
        let tail_sequence = self.presentation_tail_sequence(conversation_id)?;
        self.presentation_sequence_with_tail(conversation_id, tail_sequence)
    }

    /// Combines the caller's cleartext scan with the index and legacy archive.
    fn presentation_sequence_with_tail(
        &self,
        conversation_id: &str,
        tail_sequence: u64,
    ) -> Result<u64> {
        let index = self.read_presentation_index(conversation_id)?;
        let frontier = tail_sequence.max(index.map_or(0, |(sequence, _qualified)| sequence));
        // A legacy last-row value may be below an earlier compacted row.
        // Only the new high-water value can stand in for that archived prefix.
        if !index.is_some_and(|(_sequence, qualified)| qualified)
            && self
                .presentation_compressed_path_for(conversation_id)?
                .try_exists()?
        {
            return Ok(self
                .inspect_presentation_unlocked(conversation_id)?
                .iter()
                .map(|entry| entry.sequence)
                .fold(frontier, u64::max));
        }
        Ok(frontier)
    }

    /// Observes the next sequence without reserving it. Use the batch append
    /// operation to allocate and write under the same conversation lock.
    pub fn next_presentation_sequence(&self, conversation_id: &str) -> Result<u64> {
        Self::presentation_sequence_successor(self.latest_presentation_sequence(conversation_id)?)
    }

    fn presentation_sequence_successor(frontier: u64) -> Result<u64> {
        frontier
            .checked_add(1)
            .ok_or_else(|| TranscriptStoreError::invalid_state("presentation sequence exhausted"))
    }

    /// Streams one cleartext row at a time. Legacy explicit writes can be
    /// out of order, so the final row alone is not a sequence frontier.
    fn presentation_tail_sequence(&self, conversation_id: &str) -> Result<u64> {
        let path = self.presentation_path_for(conversation_id)?;
        let file = match Self::open_checked_presentation_tail(&path, OpenOptions::new().read(true))
        {
            Ok(file) => file,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return Ok(0),
            Err(error) => return Err(error),
        };
        Self::read_presentation_tail_frontier(BufReader::new(file), conversation_id, None)
    }

    /// Scans the cleartext rows and hashes their exact bytes in one pass.
    /// The caller keeps any observed descriptor live through append selection.
    fn observe_presentation_prefix(
        path: &Path,
        conversation_id: &str,
    ) -> Result<PresentationPrefixObservation> {
        let mut digest = Sha256::new();
        let file = match Self::open_checked_presentation_tail(path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
                return Ok(PresentationPrefixObservation {
                    sequence: 0,
                    digest: digest.finalize().into(),
                    length: 0,
                    tail: None,
                });
            }
            Err(error) => return Err(error),
        };
        let length = file.metadata()?.len();
        let mut prefix = BufReader::new((&file).take(length));
        let sequence =
            Self::read_presentation_tail_frontier(&mut prefix, conversation_id, Some(&mut digest))?;
        if prefix.get_ref().limit() != 0 || file.metadata()?.len() != length {
            return Err(TranscriptStoreError::conflict(
                "presentation tail length changed during sequence allocation",
            ));
        }
        Ok(PresentationPrefixObservation {
            sequence,
            digest: digest.finalize().into(),
            length,
            tail: Some(file),
        })
    }

    fn read_presentation_tail_frontier(
        mut reader: impl BufRead,
        conversation_id: &str,
        mut digest: Option<&mut Sha256>,
    ) -> Result<u64> {
        let mut line = String::new();
        let mut latest = 0;
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(latest);
            }
            if !line.ends_with('\n') {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation tail has an unterminated row",
                ));
            }
            if let Some(digest) = digest.as_deref_mut() {
                digest.update(line.as_bytes());
            }
            if line.trim().is_empty() {
                continue;
            }
            let entry = AgentPresentationEntry::decode(line.trim_end_matches(['\r', '\n']))?;
            if entry.conversation_id != conversation_id {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation tail belongs to a different conversation",
                ));
            }
            latest = latest.max(entry.sequence);
        }
    }

    /// Opens and checks the descriptor used for raw append or durability repair.
    /// This does not pin parent paths or establish ownership across opens.
    pub(super) fn open_checked_raw_transcript(
        path: &Path,
        options: &mut OpenOptions,
    ) -> Result<std_fs::File> {
        let file = match options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(TranscriptStoreError::conflict(
                    "transcript raw path is a symlink",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        Self::check_raw_transcript_metadata(&file.metadata()?)?;
        Ok(file)
    }

    fn check_raw_transcript_metadata(metadata: &std_fs::Metadata) -> Result<()> {
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(TranscriptStoreError::conflict(
                "transcript raw path requires a regular file with exactly one link",
            ));
        }
        Ok(())
    }

    /// Refuses a visible path change without switching the file used for I/O.
    /// The conversation lease excludes cooperating writers; this check is not
    /// a lease on the parent namespace or a fence against later replacement.
    pub(super) fn check_selected_raw_transcript(
        &self,
        conversation_id: &str,
        path: &Path,
        file: &std_fs::File,
    ) -> Result<()> {
        if self.selected_raw_path(conversation_id)? != path {
            return Err(TranscriptStoreError::conflict(
                "transcript raw file changed during reconciliation",
            ));
        }
        Self::check_raw_transcript_at(path, file)
    }

    /// Qualifies the selected name against the still-open original file.
    fn check_raw_transcript_at(path: &Path, file: &std_fs::File) -> Result<()> {
        let changed =
            || TranscriptStoreError::conflict("transcript raw file changed during reconciliation");
        let pinned = file.metadata()?;
        if pinned.nlink() == 0 {
            return Err(changed());
        }
        Self::check_raw_transcript_metadata(&pinned)?;
        let selected = match std_fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(error.into()),
        };
        if (selected.dev(), selected.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(changed());
        }
        Self::check_raw_transcript_metadata(&selected)
    }

    /// Opens the writer once for a reconciled span. A second open of an
    /// existing file must match the retained reader before either row write.
    fn open_reconciled_raw_writer(
        &self,
        conversation_id: &str,
        original_path: &Path,
        original: Option<&std_fs::File>,
        lease: &std_fs::File,
        check_root: &impl Fn() -> Result<()>,
    ) -> Result<ReconciledRawTranscript> {
        let mut options = OpenOptions::new();
        options.read(true).append(true).mode(0o600);
        let (path, file) = if let Some(original) = original {
            self.check_selected_raw_transcript(conversation_id, original_path, original)?;
            self.retire_stale_active_delete_journal(conversation_id)?;
            self.open_row_origins_for_raw_writer(conversation_id, lease, check_root)?;
            check_root()?;
            self.check_acquired_conversation_lock(conversation_id, lease)?;
            self.require_row_origins_for_raw_locked(conversation_id, original_path, original)?;
            let path = self.transcript_path_for(conversation_id)?;
            // Preparing placement can promote a legacy archive by rename.
            Self::check_raw_transcript_at(&path, original)?;
            let writer = Self::open_checked_raw_transcript(&path, &mut options)?;
            let before = original.metadata()?;
            let opened = writer.metadata()?;
            if (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
                return Err(TranscriptStoreError::conflict(
                    "transcript raw file changed during reconciliation",
                ));
            }
            (path, writer)
        } else {
            let path = self.transcript_path_for(conversation_id)?;
            let legacy = self.legacy_transcript_path_for(conversation_id)?;
            Self::check_raw_transcript_absent(&path)?;
            Self::check_raw_transcript_absent(&legacy)?;
            self.retire_stale_active_delete_journal(conversation_id)?;
            self.open_row_origins_for_raw_writer(conversation_id, lease, check_root)?;
            check_root()?;
            self.check_acquired_conversation_lock(conversation_id, lease)?;
            // An absence observation never authorizes promoting a raw file.
            self.require_row_origins_with_promotion_locked(
                conversation_id,
                LegacyRawPromotion::Preserve,
            )?;
            Self::check_raw_transcript_absent(&legacy)?;
            let writer = match Self::open_checked_raw_transcript(&path, options.create_new(true)) {
                Err(error) if error.io_kind() == Some(std::io::ErrorKind::AlreadyExists) => {
                    return Err(TranscriptStoreError::conflict(
                        "transcript raw file appeared during reconciliation",
                    ));
                }
                result => result?,
            };
            (path, writer)
        };
        Ok(ReconciledRawTranscript {
            path,
            file,
            appended_image: None,
            cut: None,
        })
    }

    /// Checks an expected byte image on the selected writer without decoding it.
    /// Setup can rename or chmod legacy RAW, so comparing timestamps across
    /// setup would reject a legitimate promotion. This is a point-in-time
    /// check; the conversation lease only excludes cooperating writers.
    fn check_raw_image(
        &self,
        conversation_id: &str,
        writer: &ReconciledRawTranscript,
        expected: [u8; 32],
        changed_message: &'static str,
    ) -> Result<()> {
        let mut file = &writer.file;
        self.check_reconciled_raw_source_locked(conversation_id, writer)?;
        let before = file.metadata()?;
        file.rewind()?;
        let mut digest = Sha256::new();
        let mut scratch = [0; 8192];
        #[cfg(test)]
        raw_frontier::WORK.with_borrow_mut(|w| {
            w.passes += 1;
            w.read += before.len();
            w.hashed += before.len();
        });
        let complete = {
            let mut prefix = file.take(before.len());
            while prefix.limit() != 0 {
                let read = prefix.read(&mut scratch)?;
                if read == 0 {
                    break;
                }
                digest.update(&scratch[..read]);
            }
            prefix.limit() == 0
        };
        self.check_reconciled_raw_source_locked(conversation_id, writer)?;
        let actual: [u8; 32] = digest.finalize().into();
        if !complete
            || actual != expected
            || !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
        {
            return Err(TranscriptStoreError::conflict(changed_message));
        }
        Ok(())
    }

    /// Checks both regular entries and dangling links without following them.
    fn check_raw_transcript_absent(path: &Path) -> Result<()> {
        match std_fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
            Ok(_) => Err(TranscriptStoreError::conflict(
                "transcript raw file appeared during reconciliation",
            )),
        }
    }

    fn prepare_transcript_append_locked(&self, conversation_id: &str) -> Result<PathBuf> {
        self.retire_stale_active_delete_journal(conversation_id)?;
        self.ensure_session_dir(conversation_id)?;
        self.ensure_row_origins_locked(conversation_id)?;
        self.transcript_path_for(conversation_id)
    }

    /// Appends one validated transcript entry while its conversation lock is held.
    fn append_one_locked(&self, entry: &TranscriptEntry) -> Result<usize> {
        self.prepare_unindexed_append(&entry.conversation_id)?;
        let path = self.prepare_transcript_append_locked(&entry.conversation_id)?;
        let mut file = Self::open_checked_raw_transcript(
            &path,
            OpenOptions::new().create(true).append(true).mode(0o600),
        )?;
        let bytes = self.write_transcript_row_locked(entry, &mut file, None)?;
        self.publish_transcript_append_catalog(&entry.conversation_id)?;
        Ok(bytes)
    }

    /// Writes and syncs a row and updates the summary, without publishing the catalog.
    fn write_transcript_row_locked(
        &self,
        entry: &TranscriptEntry,
        file: &mut std_fs::File,
        appended_digest: Option<&mut Sha256>,
    ) -> Result<usize> {
        let encoded = encode_transcript_entry(entry)?;
        file.write_all(encoded.as_bytes())?;
        file.write_all(b"\n")?;
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_transcript_append_before_sync
            .swap(false, Ordering::SeqCst)
        {
            return Err(TranscriptStoreError::from(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected transcript append failure before sync",
            )));
        }
        file.sync_all()?;
        #[cfg(test)]
        raw_frontier::WORK.with_borrow_mut(|w| w.syncs += 1);
        file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_transcript_append_before_summary
            .swap(false, Ordering::SeqCst)
        {
            return Err(TranscriptStoreError::from(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected transcript append failure before summary",
            )));
        }
        self.update_summary_after_append(entry)?;
        if let Some(digest) = appended_digest {
            digest.update(encoded.as_bytes());
            digest.update(b"\n");
        }
        Ok(encoded.len().saturating_add(1))
    }

    /// Publishes the required catalog update after the RAW and summary writes.
    fn publish_transcript_append_catalog(&self, conversation_id: &str) -> Result<()> {
        self.publish_transcript_append_catalog_checked(conversation_id, &|| Ok(()))
    }

    fn publish_transcript_append_catalog_checked(
        &self,
        conversation_id: &str,
        check_owner: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_transcript_append_before_catalog
            .swap(false, Ordering::SeqCst)
        {
            return Err(TranscriptStoreError::from(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected transcript append failure before catalog",
            )));
        }
        self.upsert_catalog_from_files_checked(conversation_id, None, check_owner)?;
        Ok(())
    }

    /// Reads and decodes the latest cleartext presentation entries without
    /// loading compressed historical presentation frames.
    ///
    /// Resume replay only needs a bounded visible tail. When the cleartext tail
    /// is empty because all historical rows were compacted, callers receive an
    /// empty vector and can fall back to transcript metadata or recent text.
    /// Like full replay, this rejects aliases and nonregular cleartext files.
    pub fn inspect_recent_presentation(
        &self,
        conversation_id: &str,
        max_entries: usize,
        max_bytes: u64,
    ) -> Result<Vec<AgentPresentationEntry>> {
        if max_entries == 0 {
            return Ok(Vec::new());
        }
        if max_bytes == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "recent presentation byte limit must be non-zero",
            ));
        }
        let directory = self.session_dir_for(conversation_id)?;
        let head = PresentationHead::read(&directory, conversation_id)?;
        let path = self.presentation_path_for(conversation_id)?;
        let mut file =
            match Self::open_checked_presentation_tail(&path, OpenOptions::new().read(true)) {
                Ok(file) => file,
                Err(error)
                    if head.is_none() && error.io_kind() == Some(std::io::ErrorKind::NotFound) =>
                {
                    return Ok(Vec::new());
                }
                Err(error) => return Err(error),
            };
        let before = file.metadata()?;
        if let Some(head) = &head {
            head.check_tail(&file)?;
            self.check_presentation_head_tail(conversation_id)?;
        }
        let length = before.len();
        let start = length.saturating_sub(max_bytes);
        let seek_start = if start > 0 {
            start.saturating_sub(1)
        } else {
            0
        };
        file.seek(SeekFrom::Start(seek_start))?;
        let mut bytes = Vec::new();
        (&file).take(length - seek_start).read_to_end(&mut bytes)?;
        Self::check_selected_presentation_tail(&path, &file)?;
        if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
            || PresentationHead::read(&directory, conversation_id)? != head
        {
            return Err(TranscriptStoreError::conflict(
                "recent presentation changed during read",
            ));
        }
        // The window may start inside a row, but its final record must be
        // framed before clipping or decoding can hide an incomplete suffix.
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            return Err(TranscriptStoreError::invalid_state(
                "presentation tail has an unterminated row",
            ));
        }
        let tail_bytes = if start == 0 {
            bytes.as_slice()
        } else if bytes.first().is_some_and(|byte| *byte == b'\n') {
            &bytes[1..]
        } else if let Some(newline_index) = bytes.iter().position(|byte| *byte == b'\n') {
            &bytes[newline_index.saturating_add(1)..]
        } else {
            &[]
        };
        let text = String::from_utf8_lossy(tail_bytes);
        let lines = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        let decoded = lines
            .into_iter()
            .map(AgentPresentationEntry::decode)
            .collect::<Result<Vec<_>>>()?;
        let first = decoded.len().saturating_sub(max_entries);
        Ok(decoded[first..].to_vec())
    }

    /// Moves an oversized cleartext presentation tail into compressed history.
    ///
    /// The compressed history is an append-only zstd stream made from
    /// concatenated frames, so replay can decode the full historical prefix and
    /// then append the active cleartext tail. The caller already recovered any
    /// inherited publication under this same lease before opening `tail`.
    fn compact_presentation_tail_if_needed(
        &self,
        conversation_id: &str,
        path: &Path,
        tail: &mut std_fs::File,
    ) -> Result<()> {
        self.compact_presentation_tail(conversation_id, path, tail, None)
    }

    /// For recorded writes, the bounded observation is the exact source we
    /// may reclaim. Never enter the legacy recovery reader on this path.
    fn compact_presentation_tail(
        &self,
        conversation_id: &str,
        path: &Path,
        tail: &mut std_fs::File,
        recorded_prefix: Option<&PresentationPrefixObservation>,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(replace) = BEFORE_PRESENTATION_COMPACTION.with(|probe| probe.take()) {
            replace(path);
        }
        Self::check_selected_presentation_tail(path, tail)?;
        let length = tail.metadata()?.len();
        if recorded_prefix.is_none() && length < self.presentation_compaction_threshold {
            return Ok(());
        }
        let mut data = Vec::new();
        tail.seek(SeekFrom::Start(0))?;
        if let Some(prefix) = recorded_prefix {
            if length != prefix.length {
                return Err(TranscriptStoreError::conflict(
                    "recorded compaction source length changed",
                ));
            }
            (&mut *tail).take(prefix.length).read_to_end(&mut data)?;
            if data.len() as u64 != prefix.length
                || tail.metadata()?.len() != prefix.length
                || Sha256::digest(&data).as_slice() != prefix.digest
            {
                return Err(TranscriptStoreError::conflict(
                    "recorded compaction source differs from the qualified tail",
                ));
            }
        } else {
            tail.read_to_end(&mut data)?;
        }
        if data.is_empty() {
            return Ok(());
        }
        let compressed = zstd::stream::encode_all(&data[..], 0).map_err(|error| {
            TranscriptStoreError::invalid_args(format!("presentation compression failed: {error}"))
        })?;
        let directory = self.session_dir_for(conversation_id)?;
        let head = PresentationHead::read(&directory, conversation_id)?;
        let frame_offset = if let Some(head) = &head {
            head.check_tail(tail)?;
            head.bytes
        } else if recorded_prefix.is_some() {
            return Err(TranscriptStoreError::conflict(
                "recorded compaction lacks a head",
            ));
        } else {
            std_fs::metadata(self.presentation_compressed_path_for(conversation_id)?)
                .map(|metadata| metadata.len())
                .unwrap_or(0)
        };
        let compressed_path = presentation_append::head::segment(
            &directory,
            if head.is_some() { frame_offset } else { 0 },
        );
        Self::check_selected_presentation_tail(path, tail)?;
        // Publish the exact frame range and the digest of the source it consumes
        // before the frame exists, so an interrupted publication is
        // distinguishable from corruption when this store is reopened.
        let witness = PresentationCompactionWitness {
            frame_offset,
            frame_length: u64::try_from(compressed.len()).map_err(|_| {
                TranscriptStoreError::invalid_state("presentation frame length overflow")
            })?,
            source_bytes: u64::try_from(data.len()).map_err(|_| {
                TranscriptStoreError::invalid_state("presentation tail length overflow")
            })?,
            source_digest: presentation_compaction_digest(&data),
        };
        let compressed_file = if head.is_some() {
            let mut stage = super::active_metadata::Stage::create(&directory)?;
            stage.file.write_all(&compressed)?;
            stage.file.sync_all()?;
            Self::check_selected_presentation_tail(&stage.path, &stage.file)?;
            if compressed_path.try_exists()? || witness.frame_end().is_none() {
                return Err(TranscriptStoreError::conflict(
                    "presentation segment already exists or overflows",
                ));
            }
            self.publish_recorded_compaction_witness(conversation_id, &witness)?;
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                &stage.path,
                rustix::fs::CWD,
                &compressed_path,
                rustix::fs::RenameFlags::NOREPLACE,
            )
            .map_err(std::io::Error::from)?;
            Self::check_selected_presentation_tail(&compressed_path, &stage.file)?;
            stage.file.try_clone()?
        } else {
            self.write_presentation_compaction_witness(conversation_id, &witness)?;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&compressed_path)?;
            file.write_all(&compressed)?;
            file.sync_all()?;
            set_private_file_permissions(&compressed_path)?;
            file
        };
        // The compressed history name must be durable before its only cleartext
        // source is retired.
        self.sync_presentation_session_dir(conversation_id)?;

        Self::check_selected_presentation_tail(path, tail)?;
        if let Some(prefix) = recorded_prefix {
            Self::check_selected_presentation_tail(&compressed_path, &compressed_file)?;
            if tail.metadata()?.len() != prefix.length
                || compressed_file.metadata()?.len() != compressed.len() as u64
            {
                return Err(TranscriptStoreError::conflict(
                    "recorded compaction backing length changed before retirement",
                ));
            }
        }
        if let Some(head) = head {
            head.check_tail(tail)?;
            head.compacted(&directory, conversation_id, &witness)?;
        }
        // Once the frame is durable, retirement affects only the original
        // descriptor. If its name changes here, the old cleartext file may
        // already be empty when we detect the conflict. Keep the witness and
        // the durable frame for recovery; never truncate the replacement.
        #[cfg(test)]
        if let Some(replace) = BEFORE_PRESENTATION_TAIL_RETIREMENT.with(|probe| probe.take()) {
            replace(path);
        }
        tail.set_len(0)?;
        tail.sync_all()?;
        Self::check_selected_presentation_tail(path, tail)?;
        if recorded_prefix.is_some() {
            Self::check_selected_presentation_tail(&compressed_path, &compressed_file)?;
        }
        // The cleartext source is retired, so the publication is complete and
        // needs no recovery evidence.
        self.clear_presentation_compaction_witness(conversation_id)?;
        Ok(())
    }

    /// Refuses observed replacement without reopening the file for mutation.
    /// The lease orders store writers, not changes to the parent namespace.
    fn check_selected_presentation_tail(path: &Path, tail: &std_fs::File) -> Result<()> {
        let changed = || TranscriptStoreError::conflict("presentation append tail changed");
        let original = tail.metadata()?;
        let selected = match std_fs::symlink_metadata(path) {
            Ok(selected) => selected,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(error.into()),
        };
        if !selected.is_file()
            || original.nlink() != 1
            || selected.nlink() != 1
            || (original.dev(), original.ino()) != (selected.dev(), selected.ino())
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Returns the publication witness path for one conversation.
    fn presentation_compaction_witness_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        Ok(self
            .session_dir_for(conversation_id)?
            .join(SESSION_PRESENTATION_COMPACTION_FILE_NAME))
    }

    /// Use a complete, synced witness before appending any compressed bytes.
    fn publish_recorded_compaction_witness(
        &self,
        conversation_id: &str,
        witness: &PresentationCompactionWitness,
    ) -> Result<()> {
        let directory = self.session_dir_for(conversation_id)?;
        let path = self.presentation_compaction_witness_path_for(conversation_id)?;
        let mut stage = super::active_metadata::Stage::create(&directory)?;
        stage.file.write_all(witness.encode().as_bytes())?;
        stage.file.sync_all()?;
        Self::check_selected_presentation_tail(&stage.path, &stage.file)?;
        std_fs::hard_link(&stage.path, &path)?;
        drop(stage);
        self.sync_presentation_session_dir(conversation_id)
    }

    /// Reads the publication witness, treating absent or unreadable evidence as
    /// absent so legacy stores keep their strict decode behavior.
    fn read_presentation_compaction_witness(
        &self,
        conversation_id: &str,
    ) -> Result<Option<PresentationCompactionWitness>> {
        let path = self.presentation_compaction_witness_path_for(conversation_id)?;
        let Ok(file) = std_fs::File::open(&path) else {
            return Ok(None);
        };
        let mut text = String::new();
        if file.take(4097).read_to_string(&mut text).is_err() || text.len() > 4096 {
            return Ok(None);
        }
        Ok(PresentationCompactionWitness::decode(&text))
    }

    /// Publishes the exact frame range and consumed source before the frame exists.
    fn write_presentation_compaction_witness(
        &self,
        conversation_id: &str,
        witness: &PresentationCompactionWitness,
    ) -> Result<()> {
        let path = self.presentation_compaction_witness_path_for(conversation_id)?;
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        file.write_all(witness.encode().as_bytes())?;
        file.sync_all()?;
        set_private_file_permissions(&path)?;
        drop(file);
        // The new directory entry must be durable before the frame it describes.
        self.sync_presentation_session_dir(conversation_id)?;
        Ok(())
    }

    /// Retires the publication witness once the frame is committed.
    fn clear_presentation_compaction_witness(&self, conversation_id: &str) -> Result<()> {
        let path = self.presentation_compaction_witness_path_for(conversation_id)?;
        match std_fs::remove_file(&path) {
            Ok(()) => self.sync_presentation_session_dir(conversation_id),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Finishes or discards one interrupted presentation publication.
    ///
    /// A complete frame is committed: the cleartext source it consumed is retired
    /// only after the retained digest proves the tail prefix is that exact source,
    /// and newer appended rows are preserved. An incomplete frame was never
    /// committed: its bytes are discarded from the compressed history while the
    /// intact cleartext tail stays authoritative. Anything unproven is reported
    /// instead of silently dropped.
    fn recover_presentation_compaction(&self, conversation_id: &str) -> Result<()> {
        let Some(witness) = self.read_presentation_compaction_witness(conversation_id)? else {
            // No obligation exists, so any staged copy belongs to an already
            // retired generation and carries no authority.
            return self.discard_presentation_retiring(conversation_id);
        };
        let directory = self.session_dir_for(conversation_id)?;
        if let Some(head) = PresentationHead::read(&directory, conversation_id)? {
            self.require_no_pending_presentation_append_locked(conversation_id)?;
            head.recover_frame(&directory, conversation_id, &witness)?;
            return self.clear_presentation_compaction_witness(conversation_id);
        }
        let compressed_path = self.presentation_compressed_path_for(conversation_id)?;
        let compressed_len = std_fs::metadata(&compressed_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let path = self.presentation_path_for(conversation_id)?;
        let retiring_path = self.presentation_retiring_path_for(conversation_id)?;
        let tail = Self::read_checked_presentation_tail(&path)?.unwrap_or_default();
        // Evidence without any compressed history means the first publication
        // died before the file existed: nothing was ever published, and the
        // intact cleartext tail is still the only copy.
        if compressed_len == 0 && witness.frame_offset == 0 {
            self.discard_presentation_retiring(conversation_id)?;
            self.clear_presentation_compaction_witness(conversation_id)?;
            return Ok(());
        }
        if !witness.frame_is_committed(compressed_len) {
            // The frame was never fully written, so those bytes were never
            // committed. The intact cleartext tail remains authoritative.
            let compressed_file = OpenOptions::new().write(true).open(&compressed_path)?;
            if compressed_len > witness.frame_offset {
                compressed_file.set_len(witness.frame_offset)?;
                compressed_file.sync_all()?;
            }
            drop(compressed_file);
            self.sync_presentation_session_dir(conversation_id)?;
            self.discard_presentation_retiring(conversation_id)?;
            self.clear_presentation_compaction_witness(conversation_id)?;
            return Ok(());
        }
        // A complete byte range is not content proof: decode exactly the
        // published frame and require it to reproduce the recorded source before
        // retiring any cleartext bytes.
        let compressed = std_fs::read(&compressed_path)?;
        if Self::presentation_compaction_frame_source(&compressed, &witness).is_none() {
            return Err(TranscriptStoreError::invalid_state(
                "presentation compaction frame does not match its published evidence",
            ));
        }
        // The verified frame must be durable before its only other copy is retired.
        {
            let compressed_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&compressed_path)?;
            compressed_file.sync_all()?;
        }
        // A staged copy is authoritative only for the exact publication it names.
        // It survives both an interruption before the remainder install and one
        // after it, while a stage from another generation is an orphan.
        let stage = self.read_presentation_retiring(conversation_id)?;
        let matching_stage = stage.filter(|stage| {
            stage.identity.frame_offset == witness.frame_offset
                && stage.identity.frame_length == witness.frame_length
                && stage.identity.source_bytes == witness.source_bytes
                && stage.identity.source_digest == witness.source_digest
        });
        if matching_stage.is_none() && retiring_path.exists() {
            self.discard_presentation_retiring(conversation_id)?;
        }
        let source = if let Some(stage) = matching_stage {
            stage.source
        } else if tail.is_empty() {
            // The source was already retired before this interruption.
            self.clear_presentation_compaction_witness(conversation_id)?;
            return Ok(());
        } else {
            tail
        };
        let Some(retired) = witness.verified_source_prefix(&source) else {
            return Err(TranscriptStoreError::invalid_state(
                "presentation compaction overlap does not match its committed source",
            ));
        };
        if !retiring_path.exists() {
            self.write_presentation_retiring(conversation_id, &witness, &source)?;
        }
        self.replace_presentation_tail(conversation_id, &source[retired..])?;
        // Retire the phase record before dropping the staged copy: the witness must
        // never outlive the state it describes, so an interruption in cleanup leaves
        // only an inert staged file rather than a witness that demands a tail it can
        // no longer verify.
        self.clear_presentation_compaction_witness(conversation_id)?;
        self.discard_presentation_retiring(conversation_id)?;
        Ok(())
    }

    pub(crate) fn verify_restored_presentation(&self, cid: &str) -> Result<()> {
        let directory = self.session_dir_for(cid)?;
        if PresentationHead::read(&directory, cid)?.is_some() {
            if self
                .presentation_compaction_witness_path_for(cid)?
                .try_exists()?
                || self.presentation_retiring_path_for(cid)?.try_exists()?
            {
                return Err(TranscriptStoreError::conflict(
                    "restored presentation is unsettled",
                ));
            }
            PresentationHead::verify_read(&directory, cid, None)?;
        }
        Ok(())
    }

    pub(crate) fn prepare_presentation_archive(&self, cid: &str) -> Result<()> {
        let directory = self.session_dir_for(cid)?;
        if PresentationHead::read(&directory, cid)?.is_some() {
            self.recover_presentation_compaction(cid)?;
            self.check_recorded_presentation_owners(cid)?;
            PresentationHead::verify_read(&directory, cid, None)?;
        }
        Ok(())
    }

    /// Returns the staging path for a cleartext tail whose retirement is pending.
    fn presentation_retiring_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        Ok(self
            .session_dir_for(conversation_id)?
            .join(SESSION_PRESENTATION_RETIRING_FILE_NAME))
    }

    /// Reads the staged retirement record for one conversation, if present.
    fn read_presentation_retiring(
        &self,
        conversation_id: &str,
    ) -> Result<Option<PresentationRetirementStage>> {
        let path = self.presentation_retiring_path_for(conversation_id)?;
        let Ok(bytes) = std_fs::read(&path) else {
            return Ok(None);
        };
        Ok(PresentationRetirementStage::decode(&bytes))
    }

    /// Durably stages the whole tail for one exact publication generation.
    fn write_presentation_retiring(
        &self,
        conversation_id: &str,
        witness: &PresentationCompactionWitness,
        source: &[u8],
    ) -> Result<()> {
        let path = self.presentation_retiring_path_for(conversation_id)?;
        // The staged copy becomes authoritative for its publication by existing, so
        // it is published atomically with the identity it belongs to: an interrupted
        // stage write must leave the previous state, never a partial stage.
        let temp = path.with_extension("retiring.tmp");
        let stage = PresentationRetirementStage {
            identity: witness.clone(),
            source: source.to_vec(),
        };
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp)?;
            file.write_all(&stage.encode())?;
            file.sync_all()?;
        }
        set_private_file_permissions(&temp)?;
        std_fs::rename(&temp, &path)?;
        set_private_file_permissions(&path)?;
        self.sync_presentation_session_dir(conversation_id)
    }

    /// Clears a completed retirement stage. Removal is idempotent.
    fn discard_presentation_retiring(&self, conversation_id: &str) -> Result<()> {
        let path = self.presentation_retiring_path_for(conversation_id)?;
        match std_fs::remove_file(&path) {
            Ok(()) => self.sync_presentation_session_dir(conversation_id),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Returns the decoded source of one published frame when it verifies exactly.
    fn presentation_compaction_frame_source(
        compressed: &[u8],
        witness: &PresentationCompactionWitness,
    ) -> Option<Vec<u8>> {
        let start = usize::try_from(witness.frame_offset).ok()?;
        let end = usize::try_from(witness.frame_end()?).ok()?;
        if compressed.len() < end || start > end {
            return None;
        }
        let decoded = zstd::stream::decode_all(&compressed[start..end]).ok()?;
        if u64::try_from(decoded.len()).ok()? != witness.source_bytes
            || presentation_compaction_digest(&decoded) != witness.source_digest
        {
            return None;
        }
        Some(decoded)
    }

    /// Returns the committed compressed prefix described by recognized evidence.
    ///
    /// Publication evidence accounts only for its own frame range: an exact match
    /// is authoritative, a shorter file means the recorded frame was never
    /// committed, and anything the evidence does not account for is read strictly
    /// instead of being hidden. Every reader, including catalog reconstruction,
    /// must use this one policy.
    fn committed_presentation_history_len(
        &self,
        compressed_len: u64,
        witness: Option<&PresentationCompactionWitness>,
    ) -> Result<usize> {
        let committed = match witness {
            Some(witness) if witness.frame_end() == Some(compressed_len) => compressed_len,
            Some(witness) if !witness.frame_is_committed(compressed_len) => {
                witness.frame_offset.min(compressed_len)
            }
            _ => compressed_len,
        };
        usize::try_from(committed).map_err(|_| {
            TranscriptStoreError::invalid_state("presentation history length overflow")
        })
    }

    /// Replaces the cleartext tail atomically so interrupted recovery cannot lose it.
    ///
    /// The remainder is written and synced in a sibling temporary file, renamed
    /// over the tail, and the directory entry is made durable, so an interruption
    /// leaves either the previous tail or the recovered one.
    fn replace_presentation_tail(&self, conversation_id: &str, remainder: &[u8]) -> Result<()> {
        let path = self.presentation_path_for(conversation_id)?;
        let temp = path.with_extension("tsv.recovery");
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp)?;
            file.write_all(remainder)?;
            file.sync_all()?;
        }
        set_private_file_permissions(&temp)?;
        std_fs::rename(&temp, &path)?;
        set_private_file_permissions(&path)?;
        self.sync_presentation_session_dir(conversation_id)
    }

    /// Makes publication evidence and tail names durable in the session directory.
    fn sync_presentation_session_dir(&self, conversation_id: &str) -> Result<()> {
        std_fs::File::open(self.session_dir_for(conversation_id)?)?.sync_all()?;
        Ok(())
    }

    /// Reads and decodes all entries for one conversation.
    ///
    /// Returns a not-found error when the conversation file does not exist.
    pub fn inspect(&self, conversation_id: &str) -> Result<Vec<TranscriptEntry>> {
        let mut data = String::new();
        self.history_reader(conversation_id)?
            .read_to_string(&mut data)?;
        data.lines()
            .filter(|line| !line.trim().is_empty())
            .map(decode_archive_transcript_entry)
            .collect()
    }

    /// Validates the complete durable chronology at restart without retaining
    /// the archive in memory. Returns the number of contiguous committed rows.
    pub fn validate_restored_transcript(&self, conversation_id: &str) -> Result<u64> {
        self.validate_restored_transcript_with_stable_records(conversation_id, None)
    }

    /// Validates raw chronology and optionally observes original stable claims
    /// in that same pass. This never acquires another conversation lease.
    fn validate_restored_transcript_with_stable_records(
        &self,
        conversation_id: &str,
        mut stable: Option<&mut crate::StableRecordCapture>,
    ) -> Result<u64> {
        let file = self.history_reader(conversation_id)?;
        Self::visit_validated_transcript(conversation_id, file, |entry| {
            if let Some(stable) = stable.as_deref_mut() {
                stable.observe(&entry);
            }
        })
    }

    /// Validates every committed row, then returns only the retained tail.
    /// Stable provenance can still come from rows outside that tail. A zero
    /// window validates an existing archive but does not retain any rows.
    fn inspect_validated_latest_transcript(
        &self,
        conversation_id: &str,
        count: usize,
        committed_prefix_required: bool,
        mut stable: Option<&mut crate::StableRecordCapture>,
    ) -> Result<Vec<TranscriptEntry>> {
        let file = match self.history_reader(conversation_id) {
            Ok(file) => file,
            Err(error) if error.kind() == TranscriptStoreErrorKind::NotFound => {
                if count == 0 && !committed_prefix_required {
                    return Ok(Vec::new());
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let mut tail = std::collections::VecDeque::new();
        Self::visit_validated_transcript(conversation_id, file, |entry| {
            if let Some(stable) = stable.as_deref_mut() {
                stable.observe(&entry);
            }
            if count > 0 {
                if tail.len() == count {
                    tail.pop_front();
                }
                tail.push_back(entry);
            }
        })?;
        Ok(tail.into())
    }

    /// Checks chronology and exact receipt overlap in one streaming scan.
    /// The caller holds the conversation lease and supplies a validated span.
    /// Missing rows are reported separately by the committed frontier.
    pub(super) fn inspect_receipt_overlap_locked(
        &self,
        conversation_id: &str,
        entries: &[TranscriptEntry],
    ) -> Result<(u64, bool)> {
        self.inspect_receipt_overlap_for_append_locked(conversation_id, entries, false)
            .map(|(count, matches, _)| (count, matches))
    }

    /// Retains the observed source only for immediate same-lease extension.
    pub(super) fn inspect_receipt_overlap_for_append_locked(
        &self,
        conversation_id: &str,
        entries: &[TranscriptEntry],
        capture_extension: bool,
    ) -> Result<(u64, bool, Option<ValidatedRawExtension>)> {
        if let Some(observation) = self.warm_overlap(conversation_id, entries, capture_extension)? {
            return Ok(observation);
        }
        let first = entries.first().map(|entry| entry.sequence);
        let mut digest = Sha256::new();
        let (count, matches, source) = self.scan_claimed_transcript_rows_locked(
            conversation_id,
            capture_extension.then_some(&mut digest),
            |sequence| {
                first
                    .and_then(|start| sequence.checked_sub(start))
                    .and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| entries.get(index))
            },
            |_| {},
        )?;
        let extension = (capture_extension && matches && first.is_some_and(|first| first > count))
            .then(|| ValidatedRawExtension {
                source,
                committed: count,
                digest,
                present: 0,
            });
        Ok((count, matches, extension))
    }

    /// Checks overlap on the file actually synced, not a fresh path open.
    pub(super) fn inspect_reconciled_receipt_overlap_locked(
        &self,
        conversation_id: &str,
        entries: &[TranscriptEntry],
        source: &ReconciledRawTranscript,
        db: &rusqlite::Connection,
    ) -> Result<(u64, bool)> {
        if let Some(cut) = &source.cut {
            return self.verify_warm_settlement(conversation_id, source, entries, cut, db);
        }
        if let Some((count, digest)) = source.appended_image {
            self.check_raw_image(
                conversation_id,
                source,
                digest,
                "transcript raw bytes changed before receipt settlement",
            )?;
            return Ok((count, true));
        }
        self.check_reconciled_raw_source_locked(conversation_id, source)?;
        let mut file = &source.file;
        file.rewind()?;
        let first = entries.first().map(|row| row.sequence);
        let mut matches = true;
        let count = Self::visit_validated_transcript(conversation_id, file, |row| {
            if let Some(expected) = first
                .and_then(|start| row.sequence.checked_sub(start))
                .and_then(|offset| usize::try_from(offset).ok())
                .and_then(|index| entries.get(index))
            {
                matches &= expected == &row;
            }
        })?;
        Ok((count, matches))
    }

    pub(super) fn check_reconciled_raw_source_locked(
        &self,
        conversation_id: &str,
        source: &ReconciledRawTranscript,
    ) -> Result<()> {
        let selected = self.selected_raw_path(conversation_id)?;
        // Publishing the row-origins marker can promote the flat archive by
        // rename. Only that direction is valid here, and only for the same inode.
        if selected != source.path
            && (source.path != self.legacy_transcript_path_for(conversation_id)?
                || selected != self.transcript_path_for(conversation_id)?)
        {
            return Err(TranscriptStoreError::conflict(
                "transcript raw file changed during reconciliation",
            ));
        }
        Self::check_raw_transcript_at(&selected, &source.file)
    }

    /// Hashes the canonical checked archive prefix under its original lease.
    pub(super) fn checked_revalidation_prefix_locked(
        &self,
        conversation: &str,
        through: u64,
        interrupted: bool,
    ) -> Result<([u8; 32], u64)> {
        let mut digest = Sha256::new();
        digest.update(b"mez-startup-revalidated-prefix-v1\0");
        let mut encoding = Ok(());
        let mut observe = |row: &TranscriptEntry| {
            #[cfg(test)]
            REVALIDATION_ROW_DECODES.with(|count| count.set(count.get() + 1));
            if row.sequence <= through && encoding.is_ok() {
                encoding = encode_transcript_entry(row).map(|line| {
                    digest.update(line.as_bytes());
                    digest.update(b"\n");
                });
            }
        };
        let scan = if interrupted {
            let reader = self.revalidation_committed_reader(conversation)?;
            Self::visit_validated_transcript(conversation, reader, |row| observe(&row))
        } else {
            self.scan_claimed_transcript_rows_locked(conversation, None, |_| None, observe)
                .map(|(count, _, _)| count)
        };
        // A zero-row checkpoint does not require an archive to exist.
        let count = match scan {
            Ok(count) => count,
            Err(error) if through == 0 && error.kind() == TranscriptStoreErrorKind::NotFound => {
                return Ok((digest.finalize().into(), 0));
            }
            Err(error) => return Err(error),
        };
        if count < through {
            return Err(TranscriptStoreError::conflict(
                "revalidated archive no longer meets its saved checkpoint frontier; repair or use /new",
            ));
        }
        encoding?;
        Ok((digest.finalize().into(), count))
    }

    /// Checks a sparse set of original row claims against the selected archive.
    pub(super) fn inspect_claimed_transcript_rows_locked<'a>(
        &self,
        conversation_id: &str,
        expected: impl FnMut(u64) -> Option<&'a TranscriptEntry>,
    ) -> Result<(u64, bool)> {
        self.scan_claimed_transcript_rows_locked(conversation_id, None, expected, |_| {})
            .map(|(count, matches, _)| (count, matches))
    }

    fn scan_claimed_transcript_rows_locked<'a>(
        &self,
        conversation_id: &str,
        digest: Option<&mut Sha256>,
        mut expected: impl FnMut(u64) -> Option<&'a TranscriptEntry>,
        mut observe: impl FnMut(&TranscriptEntry),
    ) -> Result<(u64, bool, ReconciledRawTranscript)> {
        let path = self.selected_raw_path(conversation_id)?;
        let file = self
            .reconciliation_reader(conversation_id, &path)
            .map_err(|error| {
                if error.io_kind() == Some(std::io::ErrorKind::NotFound) {
                    TranscriptStoreError::new(
                        TranscriptStoreErrorKind::NotFound,
                        "conversation transcript not found",
                    )
                } else {
                    error
                }
            })?;
        self.check_selected_raw_transcript(conversation_id, &path, &file)?;
        let before = file.metadata()?;
        let mut matches = true;
        let count =
            Self::visit_validated_transcript_rows(conversation_id, &file, 0, digest, |durable| {
                if let Some(expected) = expected(durable.sequence) {
                    matches &= &durable == expected;
                }
                observe(&durable);
            })?;
        self.check_selected_raw_transcript(conversation_id, &path, &file)?;
        if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
            || !crate::prefix_seal::raw_observation_unchanged(
                &before,
                &std_fs::symlink_metadata(&path)?,
            )
        {
            return Err(TranscriptStoreError::conflict(
                "transcript raw file changed during receipt overlap observation",
            ));
        }
        Ok((
            count,
            matches,
            ReconciledRawTranscript {
                path,
                file,
                appended_image: None,
                cut: None,
            },
        ))
    }

    /// Streams raw rows from an already selected and opened archive. The
    /// caller owns path selection, locking and any required recovery.
    pub(super) fn visit_validated_transcript(
        conversation_id: &str,
        file: impl Read,
        observe: impl FnMut(TranscriptEntry),
    ) -> Result<u64> {
        Self::visit_validated_transcript_suffix(conversation_id, file, 0, observe)
    }

    /// Continues strict validation after an already qualified contiguous prefix.
    pub(super) fn visit_validated_transcript_suffix(
        conversation_id: &str,
        file: impl Read,
        count: u64,
        observe: impl FnMut(TranscriptEntry),
    ) -> Result<u64> {
        Self::visit_validated_transcript_rows(conversation_id, file, count, None, observe)
    }

    /// Optionally hashes the original framed bytes in the same validation pass.
    fn visit_validated_transcript_rows(
        conversation_id: &str,
        file: impl Read,
        mut count: u64,
        mut digest: Option<&mut Sha256>,
        mut observe: impl FnMut(TranscriptEntry),
    ) -> Result<u64> {
        #[cfg(test)]
        raw_frontier::WORK.with_borrow_mut(|w| w.passes += 1);
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            #[cfg(test)]
            raw_frontier::WORK.with_borrow_mut(|w| {
                w.read += line.len() as u64;
                if digest.is_some() {
                    w.hashed += line.len() as u64;
                }
            });
            if !line.ends_with('\n') {
                return Err(TranscriptStoreError::invalid_state(
                    "restored transcript has an unterminated row",
                ));
            }
            let entry = decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?;
            count = count.checked_add(1).ok_or_else(|| {
                TranscriptStoreError::invalid_state("restored transcript sequence overflow")
            })?;
            if entry.conversation_id != conversation_id || entry.sequence != count {
                return Err(TranscriptStoreError::invalid_state(
                    "restored transcript contains missing, reordered, or foreign rows",
                ));
            }
            if let Some(digest) = digest.as_deref_mut() {
                digest.update(line.as_bytes());
            }
            observe(entry);
            line.clear();
        }
        Ok(count)
    }

    /// Reads a complete committed archive once while validating its chronology.
    /// The caller holds the conversation lock through this scan and merge.
    pub(super) fn inspect_validated_transcript(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<TranscriptEntry>> {
        let mut entries = Vec::new();
        let mut reader = BufReader::new(self.history_reader(conversation_id)?);
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            if !line.ends_with('\n') {
                return Err(TranscriptStoreError::invalid_state(
                    "restored transcript has an unterminated row",
                ));
            }
            let entry = decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?;
            let expected = u64::try_from(entries.len())
                .ok()
                .and_then(|count| count.checked_add(1))
                .ok_or_else(|| {
                    TranscriptStoreError::invalid_state("restored transcript sequence overflow")
                })?;
            if entry.conversation_id != conversation_id || entry.sequence != expected {
                return Err(TranscriptStoreError::invalid_state(
                    "restored transcript contains missing, reordered, or foreign rows",
                ));
            }
            entries.push(entry);
            line.clear();
        }
        Ok(entries)
    }

    /// Validates the complete archive and every captured receipt under the append lock,
    /// retaining turn-owned rows, catalog identities, and selected occurrences
    /// with their lifecycle controls.
    fn inspect_validated_transcript_for_turn(
        &self,
        conversation_id: &str,
        turn_id: &str,
        committed_prefix_required: bool,
        pending: &[TranscriptEntry],
        occurrences: Option<&BTreeSet<mez_agent::ContextBlockOccurrenceId>>,
    ) -> Result<ConversationTranscriptView> {
        let selected = |entry: &TranscriptEntry| -> Result<bool> {
            if entry.turn_id == turn_id
                || matches!(
                    mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content),
                    Some(mez_agent::TranscriptContextEvent::McpCatalogSnapshot { .. })
                )
            {
                return Ok(true);
            }
            if let Some(occurrences) = occurrences
                && entry.role == mez_agent::TranscriptRole::System
                && let Some(control) =
                    mez_agent::transcript::TranscriptExecutionStateRecord::from_transcript_content(
                        &entry.content,
                    )?
            {
                return Ok(control
                    .state()
                    .members()
                    .iter()
                    .any(|(id, _)| occurrences.contains(id)));
            }
            if let Some(occurrences) = occurrences
                && entry.role == mez_agent::TranscriptRole::System
                && let Some(control) =
                    mez_agent::transcript::TranscriptPeerStateRecord::from_transcript_content(
                        &entry.content,
                    )?
            {
                return Ok(occurrences.contains(&control.state().occurrence()));
            }
            if let Some(occurrences) = occurrences
                && entry.role == mez_agent::TranscriptRole::System
                && let Some(record) =
                    mez_agent::transcript::TranscriptContextRecord::from_transcript_content(
                        &entry.content,
                    )?
            {
                return Ok(occurrences.contains(&record.record().occurrence_id()));
            }
            Ok(false)
        };
        let path = self.existing_transcript_path_for(conversation_id)?;
        if !path.exists() && committed_prefix_required {
            return Err(TranscriptStoreError::invalid_state(
                "required transcript archive is missing",
            ));
        }
        let mut receipts = BTreeMap::<u64, &TranscriptEntry>::new();
        for entry in pending {
            if entry.conversation_id != conversation_id {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript snapshot contains a foreign conversation",
                ));
            }
            if let Some(previous) = receipts.insert(entry.sequence, entry)
                && previous != entry
            {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript snapshot sequence has conflicting contents",
                ));
            }
        }
        let mut committed = Vec::new();
        let mut line = String::new();
        let mut expected = 0u64;
        if path.exists() {
            let mut reader = BufReader::new(self.history_reader(conversation_id)?);
            while reader.read_line(&mut line)? != 0 {
                if !line.ends_with('\n') {
                    return Err(TranscriptStoreError::invalid_state(
                        "restored transcript has an unterminated row",
                    ));
                }
                let entry = decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?;
                expected = expected.checked_add(1).ok_or_else(|| {
                    TranscriptStoreError::invalid_state("restored transcript sequence overflow")
                })?;
                if entry.conversation_id != conversation_id || entry.sequence != expected {
                    return Err(TranscriptStoreError::invalid_state(
                        "restored transcript contains missing, reordered, or foreign rows",
                    ));
                }
                if let Some(receipt) = receipts.get(&entry.sequence)
                    && **receipt != entry
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "transcript snapshot sequence has conflicting contents",
                    ));
                }
                if selected(&entry)? {
                    committed.push(entry);
                }
                line.clear();
            }
        }
        let mut next = expected.checked_add(1).ok_or_else(|| {
            TranscriptStoreError::invalid_state("restored transcript sequence overflow")
        })?;
        let mut logical = committed.clone();
        for (sequence, receipt) in receipts {
            if sequence <= expected {
                continue;
            }
            if sequence != next {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript logical history contains a missing sequence",
                ));
            }
            next = next.checked_add(1).ok_or_else(|| {
                TranscriptStoreError::invalid_state("transcript logical history sequence overflow")
            })?;
            if selected(receipt)? {
                logical.push(receipt.clone());
            }
        }
        Ok(ConversationTranscriptView { committed, logical })
    }

    /// Reads a validated committed prefix through an inclusive captured boundary.
    /// A later append cannot change the fork source even if it is on disk by read time.
    fn inspect_validated_transcript_through(
        &self,
        conversation_id: &str,
        through_sequence: u64,
    ) -> Result<Vec<TranscriptEntry>> {
        let mut entries = Vec::new();
        let mut reader = BufReader::new(self.history_reader(conversation_id)?);
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            if !line.ends_with('\n') {
                return Err(TranscriptStoreError::invalid_state(
                    "restored transcript has an unterminated row",
                ));
            }
            let entry = decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?;
            let expected = u64::try_from(entries.len())
                .ok()
                .and_then(|count| count.checked_add(1))
                .ok_or_else(|| {
                    TranscriptStoreError::invalid_state("restored transcript sequence overflow")
                })?;
            if entry.conversation_id != conversation_id || entry.sequence != expected {
                return Err(TranscriptStoreError::invalid_state(
                    "restored transcript contains missing, reordered, or foreign rows",
                ));
            }
            entries.push(entry);
            line.clear();
            if expected == through_sequence {
                break;
            }
        }
        Ok(entries)
    }

    /// Reads a bounded durable projection and merges captured queued or worker-owned
    /// rows for replay. Only `committed` may justify a selective publication.
    /// An absent archive is an empty first write only if no committed prefix was
    /// previously observed; missing historical archives remain integrity errors.
    pub fn conversation_transcript_view(
        &self,
        conversation_id: &str,
        read: ConversationTranscriptRead,
        committed_prefix_required: bool,
        pending: &[TranscriptEntry],
    ) -> Result<ConversationTranscriptView> {
        validate_conversation_id(conversation_id)?;
        // Hold the append lane throughout validation and inspection. A writer
        // emits the row and its terminator in separate writes, so an unlocked
        // scan can otherwise mistake a healthy in-flight append for corruption.
        let conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        self.conversation_transcript_view_locked(
            conversation_id,
            read,
            committed_prefix_required,
            pending,
            &conversation_lock,
        )
    }

    /// Reads checked history with an interruptible wait for the append lease.
    /// The frontier comes from the same lease as the history; the caller must
    /// still validate its live owner before using either observation.
    pub fn conversation_transcript_view_and_next_cancellable(
        &self,
        conversation_id: &str,
        read: ConversationTranscriptRead,
        committed_prefix_required: bool,
        pending: &[TranscriptEntry],
        cancelled: impl Fn() -> bool,
    ) -> Result<(ConversationTranscriptView, u64)> {
        validate_conversation_id(conversation_id)?;
        let lease = self.acquire_cancellable_conversation_lock(
            conversation_id,
            cancelled,
            "provider bookkeeping cancelled while waiting for the transcript lock",
            true,
        )?;
        let view = self.conversation_transcript_view_locked(
            conversation_id,
            read,
            committed_prefix_required,
            pending,
            &lease,
        )?;
        let next = match self.next_sequence(conversation_id) {
            Err(error) if error.kind() == TranscriptStoreErrorKind::NotFound => 1,
            result => result?,
        };
        Ok((view, next))
    }

    /// Reads the checked view while the caller retains this conversation's
    /// mutation lease. Only transcript-owned snapshot readers may use this
    /// boundary; acquiring another descriptor here would recursively deadlock.
    pub(super) fn conversation_transcript_view_locked(
        &self,
        conversation_id: &str,
        read: ConversationTranscriptRead,
        committed_prefix_required: bool,
        pending: &[TranscriptEntry],
        _conversation_lock: &std::fs::File,
    ) -> Result<ConversationTranscriptView> {
        self.conversation_transcript_view_with_stable_records_locked(
            conversation_id,
            read,
            committed_prefix_required,
            pending,
            _conversation_lock,
            None,
        )
    }

    /// Adds a source observer to existing validation/merge without extra I/O.
    /// Ordinary bookkeeping callers keep the raw-only locked projection above.
    pub(super) fn conversation_transcript_view_with_stable_records_locked(
        &self,
        conversation_id: &str,
        read: ConversationTranscriptRead,
        committed_prefix_required: bool,
        pending: &[TranscriptEntry],
        _conversation_lock: &std::fs::File,
        mut stable: Option<&mut crate::StableRecordCapture>,
    ) -> Result<ConversationTranscriptView> {
        if let ConversationTranscriptRead::Through(through) = read
            && let Some(stable) = stable.as_deref_mut()
        {
            stable.restrict(through);
        }
        if self.active_delete_pending(conversation_id)? {
            return Err(TranscriptStoreError::invalid_state(
                "conversation publication or deletion is incomplete",
            ));
        }
        if let ConversationTranscriptRead::After(through_sequence) = read
            && through_sequence > 0
            && self.next_sequence(conversation_id)? <= through_sequence
        {
            return Err(TranscriptStoreError::invalid_state(
                "transcript replay boundary is absent from the durable archive",
            ));
        }
        if matches!(read, ConversationTranscriptRead::After(_))
            && self.existing_transcript_path_for(conversation_id)?.exists()
        {
            self.validate_restored_transcript_with_stable_records(
                conversation_id,
                stable.as_deref_mut(),
            )?;
        }
        // Pending receipts may fill a logical gap but cannot repair missing
        // committed history. The full read validates and collects in one pass.
        let committed = match read {
            ConversationTranscriptRead::All => self.inspect_validated_transcript(conversation_id),
            ConversationTranscriptRead::ForTurn(turn_id)
            | ConversationTranscriptRead::ForTurnAndOccurrences(turn_id, _) => {
                let view = self.inspect_validated_transcript_for_turn(
                    conversation_id,
                    turn_id,
                    committed_prefix_required,
                    pending,
                    match read {
                        ConversationTranscriptRead::ForTurnAndOccurrences(_, occurrences) => {
                            Some(occurrences)
                        }
                        _ => None,
                    },
                )?;
                if let Some(stable) = stable.as_deref_mut() {
                    for row in &view.logical {
                        stable.observe(row);
                    }
                }
                return Ok(view);
            }
            ConversationTranscriptRead::Through(sequence) => {
                self.inspect_validated_transcript_through(conversation_id, sequence)
            }
            ConversationTranscriptRead::Latest(count) => self.inspect_validated_latest_transcript(
                conversation_id,
                count,
                committed_prefix_required,
                stable.as_deref_mut(),
            ),
            ConversationTranscriptRead::After(sequence) => {
                self.inspect_after_sequence(conversation_id, sequence)
            }
        };
        let committed = match committed {
            Ok(rows) => rows,
            Err(error)
                if error.kind() == TranscriptStoreErrorKind::NotFound
                    && committed_prefix_required =>
            {
                return Err(TranscriptStoreError::invalid_state(
                    "required transcript archive is missing",
                ));
            }
            Err(error)
                if error.kind() == TranscriptStoreErrorKind::NotFound
                    && !committed_prefix_required =>
            {
                let mut next_sequence = 1u64;
                let mut seen = BTreeMap::new();
                let invalid_prefix = pending.iter().any(|entry| {
                    if let Some(previous) = seen.insert(entry.sequence, entry) {
                        return previous != entry;
                    }
                    if entry.sequence != next_sequence {
                        return true;
                    }
                    next_sequence = next_sequence.saturating_add(1);
                    false
                });
                if matches!(read, ConversationTranscriptRead::After(sequence) if sequence > 0)
                    || invalid_prefix
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "missing transcript cannot be an empty first-write prefix",
                    ));
                }
                Vec::new()
            }
            Err(error) => return Err(error),
        };
        Self::merge_checked_transcript_rows(conversation_id, read, pending, committed, stable)
    }

    /// Selects the current window from the complete checked legacy archive
    /// captured by the caller under the same lease. No intervening recovery
    /// may have modified that archive. Stable carriers outside the window
    /// still participate, exactly as in the streaming Latest reader.
    pub(super) fn latest_from_checked_legacy_rows_locked(
        &self,
        conversation_id: &str,
        count: usize,
        pending: &[TranscriptEntry],
        mut rows: Vec<TranscriptEntry>,
        stable: &mut crate::StableRecordCapture,
    ) -> Result<ConversationTranscriptView> {
        if self.active_delete_pending(conversation_id)? {
            return Err(TranscriptStoreError::invalid_state(
                "conversation publication or deletion is incomplete",
            ));
        }
        for row in &rows {
            stable.observe(row);
        }
        let first = rows.len().saturating_sub(count);
        let rows = if first == 0 {
            rows
        } else {
            // The result can outlive the lease; retain only tail-sized storage.
            rows.split_off(first)
        };
        Self::merge_checked_transcript_rows(
            conversation_id,
            ConversationTranscriptRead::Latest(count),
            pending,
            rows,
            Some(stable),
        )
    }

    /// Shared exact pending overlap and logical chronology checks. Callers
    /// must provide a validated contiguous committed interval.
    fn merge_checked_transcript_rows(
        conversation_id: &str,
        read: ConversationTranscriptRead,
        pending: &[TranscriptEntry],
        committed: Vec<TranscriptEntry>,
        stable: Option<&mut crate::StableRecordCapture>,
    ) -> Result<ConversationTranscriptView> {
        // Each reader above returns a validated contiguous committed interval.
        // Check overlaps by offset and keep only pending-only rows in the index.
        let first_committed = committed.first().map(|row| row.sequence);
        let mut pending_only = BTreeMap::new();
        for entry in pending {
            if entry.conversation_id != conversation_id {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript snapshot contains a foreign conversation",
                ));
            }
            if let ConversationTranscriptRead::After(sequence) = read
                && entry.sequence <= sequence
            {
                continue;
            }
            if let ConversationTranscriptRead::Through(sequence) = read
                && entry.sequence > sequence
            {
                continue;
            }
            let overlap = first_committed
                .and_then(|first| entry.sequence.checked_sub(first))
                .and_then(|offset| usize::try_from(offset).ok())
                .and_then(|offset| committed.get(offset));
            if let Some(existing) = overlap.or_else(|| pending_only.get(&entry.sequence).copied()) {
                if existing != entry {
                    return Err(TranscriptStoreError::invalid_state(
                        "transcript snapshot sequence has conflicting contents",
                    ));
                }
            } else {
                pending_only.insert(entry.sequence, entry);
            }
        }
        let mut logical = Vec::with_capacity(committed.len() + pending_only.len());
        let mut pending_only = pending_only.into_values().peekable();
        if let Some(first) = first_committed {
            while let Some(row) = pending_only.next_if(|row| row.sequence < first) {
                logical.push(row.clone());
            }
        }
        logical.extend(committed.iter().cloned());
        logical.extend(pending_only.cloned());
        if let ConversationTranscriptRead::Through(sequence) = read
            && logical.last().is_none_or(|entry| entry.sequence < sequence)
        {
            return Err(TranscriptStoreError::invalid_state(
                "fork source transcript is missing its captured high-water row",
            ));
        }
        if (matches!(
            read,
            ConversationTranscriptRead::All | ConversationTranscriptRead::Through(_)
        ) && logical.first().is_some_and(|first| first.sequence != 1))
            || (matches!(read, ConversationTranscriptRead::After(sequence)
                if logical.first().is_some_and(|first| sequence.checked_add(1) != Some(first.sequence))))
            || logical
                .windows(2)
                .any(|pair| pair[0].sequence.checked_add(1) != Some(pair[1].sequence))
        {
            return Err(TranscriptStoreError::invalid_state(
                "transcript logical history contains a missing sequence",
            ));
        }
        if let ConversationTranscriptRead::Latest(count) = read {
            let first = logical.len().saturating_sub(count);
            logical.drain(..first);
        }
        if let Some(stable) = stable {
            for row in &logical {
                stable.observe(row);
            }
        }
        Ok(ConversationTranscriptView { committed, logical })
    }

    /// Returns a canonical SHA-256 revision covering every persisted entry field.
    pub fn transcript_entry_revision(&self, entry: &TranscriptEntry) -> Result<String> {
        let encoded = encode_transcript_entry(entry)?;
        Ok(Sha256::digest(encoded.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }

    /// Replaces only one transcript entry's content when its full revision and
    /// pane identity still match, then atomically rebuilds derived metadata.
    ///
    /// Under the same lock used by epoch publication, refuses any row covered
    /// by the committed prefix or an inclusive selective range. Missing or
    /// corrupt required epoch metadata also fails before any transcript,
    /// summary, or catalog rewrite; uncovered rows retain ordinary CAS behavior.
    pub fn compare_and_swap_entry_content(
        &self,
        conversation_id: &str,
        sequence: u64,
        pane_id: &str,
        expected_revision: &str,
        content: String,
    ) -> Result<CompareAndSwapTranscriptEntryResult> {
        validate_conversation_id(conversation_id)?;
        if sequence == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "transcript entry sequence must be non-zero",
            ));
        }
        if expected_revision.len() != 64
            || !expected_revision
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(TranscriptStoreError::invalid_args(
                "transcript entry revision must be a lowercase SHA-256 digest",
            ));
        }
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        self.require_unverified_edit_locked(conversation_id, sequence)?;
        let existing_path = self.existing_transcript_path_for(conversation_id)?;
        if !existing_path.exists() {
            return Ok(CompareAndSwapTranscriptEntryResult::Deleted);
        }
        if self.has_replay_manifest(conversation_id)? {
            return self.compare_and_swap_replay_content_locked(
                conversation_id,
                sequence,
                pane_id,
                expected_revision,
                content,
                &_conversation_lock,
            );
        }
        if self
            .compaction_epoch_locked(conversation_id)?
            .is_some_and(|epoch| {
                sequence <= epoch.through_sequence
                    || epoch.ranges.iter().any(|range| {
                        (range.first_sequence..=range.through_sequence).contains(&sequence)
                    })
            })
        {
            return Err(TranscriptStoreError::invalid_state(
                "cannot edit transcript history already represented by a compaction epoch",
            ));
        }
        let mut entries = self.inspect(conversation_id)?;
        let Some(entry) = entries.iter_mut().find(|entry| entry.sequence == sequence) else {
            return Ok(CompareAndSwapTranscriptEntryResult::Deleted);
        };
        if entry.pane_id != pane_id {
            return Ok(CompareAndSwapTranscriptEntryResult::WrongPane);
        }
        let current_revision = self.transcript_entry_revision(entry)?;
        if current_revision != expected_revision {
            return Ok(CompareAndSwapTranscriptEntryResult::Stale { current_revision });
        }
        if entry.role == mez_agent::TranscriptRole::System {
            use mez_agent::transcript::TranscriptSettlementAudit as Audit;
            if Audit::is_audit_row(entry)?
                || Audit::is_audit_row(&TranscriptEntry {
                    content: content.clone(),
                    ..entry.clone()
                })?
            {
                return Err(TranscriptStoreError::invalid_state(
                    "cannot edit original completion settlement audit records",
                ));
            }
        }
        if entry.role == mez_agent::TranscriptRole::System
            && (mez_agent::transcript::TranscriptPeerStateRecord::from_transcript_content(
                &entry.content,
            )?
            .is_some()
                || mez_agent::transcript::TranscriptPeerStateRecord::from_transcript_content(
                    &content,
                )?
                .is_some())
        {
            return Err(TranscriptStoreError::invalid_state(
                "cannot edit original peer lifecycle controls",
            ));
        }
        // Lifecycle rows are original producer records, not editable model
        // text. Ordinary CAS cannot create or revise a closure claim, including
        // before the first head exists. User-role literal text stays ordinary.
        if entry.role == mez_agent::TranscriptRole::System
            && (mez_agent::transcript::TranscriptExecutionStateRecord::from_transcript_content(
                &entry.content,
            )?
            .is_some()
                || mez_agent::transcript::TranscriptExecutionStateRecord::from_transcript_content(
                    &content,
                )?
                .is_some())
        {
            return Err(TranscriptStoreError::invalid_state(
                "cannot edit original execution lifecycle control records",
            ));
        }
        let original = entry.clone();
        entry.content = content;
        entry.validate()?;
        let updated = entry.clone();
        self.ensure_custody_receipts_settled_locked(conversation_id)?;
        self.preserve_edited_row_origin_locked(&original, &updated)?;
        let existing_path = self.existing_transcript_path_for(conversation_id)?;
        self.rewrite_transcript_locked(conversation_id, &existing_path, &entries, None)?;
        Ok(CompareAndSwapTranscriptEntryResult::Updated(updated))
    }

    /// Deletes one transcript entry identified by its current sequence number.
    ///
    /// Surviving entries retain transcript order and are renumbered contiguously
    /// before an atomic file replacement. The saved-session summary is rebuilt
    /// from the rewritten transcript so later appends and session listings stay
    /// consistent. Returns `false` without mutation when the sequence is absent.
    pub fn delete_entry(&self, conversation_id: &str, sequence: u64) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        if sequence == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "transcript entry sequence must be non-zero",
            ));
        }
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        self.require_unverified_resequence_locked(conversation_id)?;
        if self.has_replay_manifest(conversation_id)? {
            self.replay_epoch_snapshot_locked(conversation_id)?;
            return Err(TranscriptStoreError::invalid_state(
                "cannot renumber transcript sequences while a compaction epoch is committed",
            ));
        }
        if self.compaction_epoch_locked(conversation_id)?.is_some() {
            return Err(TranscriptStoreError::invalid_state(
                "cannot renumber transcript sequences while a compaction epoch is committed",
            ));
        }
        let mut entries = self.inspect(conversation_id)?;
        let Some(index) = entries.iter().position(|entry| entry.sequence == sequence) else {
            return Ok(false);
        };
        if self.has_unsettled_append_receipts_locked(conversation_id, &_conversation_lock)? {
            return Err(TranscriptStoreError::conflict(
                "transcript resequence requires append receipts to settle",
            ));
        }
        self.ensure_custody_receipts_settled_locked(conversation_id)?;
        let old_origins = self.transcript_row_origins_locked(conversation_id, &entries)?;
        // First import may promote the legacy root path without changing bytes.
        let existing_path = self.existing_transcript_path_for(conversation_id)?;
        entries.remove(index);
        let mut origins = super::TranscriptRowOrigins::new();
        for (index, entry) in entries.iter_mut().enumerate() {
            let origin = old_origins.get(&entry.sequence).copied().ok_or_else(|| {
                TranscriptStoreError::invalid_state("surviving transcript row origin is missing")
            })?;
            entry.sequence = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
            origins.insert(entry.sequence, origin);
            entry.validate()?;
        }

        self.rewrite_transcript_locked(conversation_id, &existing_path, &entries, Some(&origins))?;
        Ok(true)
    }

    /// Atomically replaces one transcript while its conversation lock is held,
    /// then rebuilds the summary sidecar and saved-session catalog row.
    fn rewrite_transcript_locked(
        &self,
        conversation_id: &str,
        existing_path: &Path,
        entries: &[TranscriptEntry],
        origins: Option<&super::TranscriptRowOrigins>,
    ) -> Result<()> {
        self.ensure_custody_receipts_settled_locked(conversation_id)?;
        let session_dir = self.ensure_session_dir(conversation_id)?;
        let path = self.transcript_path_for(conversation_id)?;
        let temp_path = session_dir.join("history.tsv.tmp");
        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp_path)?;
            for entry in entries {
                file.write_all(encode_transcript_entry(entry)?.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
        }
        set_private_file_permissions(&temp_path)?;
        if let Some(origins) = origins {
            self.prepare_row_origins_rewrite_locked(
                conversation_id,
                existing_path,
                entries,
                origins,
            )?;
        }
        std_fs::rename(&temp_path, &path)?;
        std_fs::File::open(&session_dir)?.sync_all()?;
        if origins.is_some() {
            self.recover_row_origins_rewrite_locked(conversation_id)?;
        }
        set_private_file_permissions(&path)?;
        if existing_path != path && existing_path.exists() {
            std_fs::remove_file(existing_path)?;
        }

        self.finish_content_edit_metadata_locked(conversation_id, entries)
    }

    /// Rebuilds derived listing metadata only after an owned raw/typed edit has
    /// installed its coherent source. Recovery retries this under the same
    /// conversation lease before retiring the exact operation intent.
    pub(super) fn finish_content_edit_metadata_locked(
        &self,
        conversation_id: &str,
        entries: &[TranscriptEntry],
    ) -> Result<()> {
        let session_dir = self.ensure_session_dir(conversation_id)?;
        if let Some(summary) = summarize_conversation(entries.to_vec()) {
            self.write_summary_sidecar(&summary)?;
        } else {
            let summary_path = session_dir.join(SESSION_SUMMARY_FILE_NAME);
            if summary_path.exists() {
                std_fs::remove_file(summary_path)?;
            }
        }
        self.upsert_catalog_from_files(conversation_id, None)?;
        Ok(())
    }

    /// Reads and decodes the latest entries for one conversation without
    /// loading the entire transcript file.
    ///
    /// The reader seeks from the end of the append-only TSV file, discards a
    /// partial first line when the read starts in the middle of the file, and
    /// returns at most `max_entries` decoded records. This keeps model-context
    /// assembly bounded even when an older transcript grew unexpectedly.
    pub fn inspect_recent(
        &self,
        conversation_id: &str,
        max_entries: usize,
        max_bytes: u64,
    ) -> Result<Vec<TranscriptEntry>> {
        self.inspect_recent_raw(conversation_id, max_entries, max_bytes, false)
    }

    fn inspect_recent_raw(
        &self,
        conversation_id: &str,
        max_entries: usize,
        max_bytes: u64,
        strict_utf8: bool,
    ) -> Result<Vec<TranscriptEntry>> {
        if max_entries == 0 {
            return Ok(Vec::new());
        }
        if max_bytes == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "recent transcript byte limit must be non-zero",
            ));
        }
        let mut file = self.history_reader(conversation_id)?;
        let length = file.metadata()?.len();
        let start = length.saturating_sub(max_bytes);
        let seek_start = if start > 0 {
            start.saturating_sub(1)
        } else {
            0
        };
        if seek_start > 0 {
            file.seek(SeekFrom::Start(seek_start))?;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let tail_bytes = if start == 0 {
            bytes.as_slice()
        } else if bytes.first().is_some_and(|byte| *byte == b'\n') {
            &bytes[1..]
        } else if let Some(newline_index) = bytes.iter().position(|byte| *byte == b'\n') {
            &bytes[newline_index.saturating_add(1)..]
        } else {
            &[]
        };
        let text = if strict_utf8 {
            std::borrow::Cow::Borrowed(raw_summary_text(tail_bytes)?)
        } else {
            String::from_utf8_lossy(tail_bytes)
        };
        let lines = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        let decoded = lines
            .into_iter()
            .map(decode_archive_transcript_entry)
            .collect::<Result<Vec<_>>>()?;
        let first = decoded.len().saturating_sub(max_entries);
        Ok(decoded[first..].to_vec())
    }

    /// Reads exactly the latest transcript records without decoding older
    /// append-only history.
    ///
    /// Unlike [`Self::inspect_recent`], this reader keeps seeking backwards
    /// until it has found `max_entries` complete records. It therefore
    /// preserves the captured replay count even when retained records exceed a
    /// fixed byte window, while avoiding any decode work for compacted prefixes.
    pub fn inspect_latest_entries(
        &self,
        conversation_id: &str,
        max_entries: usize,
    ) -> Result<Vec<TranscriptEntry>> {
        if max_entries == 0 {
            return Ok(Vec::new());
        }
        let mut file = self.history_reader(conversation_id)?;
        let mut first_line = String::new();
        BufReader::new(&file).read_line(&mut first_line)?;
        if !first_line.is_empty() && {
            let first = decode_archive_transcript_entry(first_line.trim_end_matches(['\r', '\n']))?;
            first.sequence != 1 || first.conversation_id != conversation_id
        } {
            return Err(TranscriptStoreError::invalid_state(
                "transcript archive is missing its leading history",
            ));
        }
        const READ_CHUNK_BYTES: usize = 64 * 1024;
        let mut position = file.metadata()?.len();
        if position > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut terminator = [0];
            file.read_exact(&mut terminator)?;
            if terminator[0] != b'\n' {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript archive ends with an incomplete row",
                ));
            }
        }
        let mut prefix = Vec::new();
        let mut lines = Vec::with_capacity(max_entries);
        while position > 0 && lines.len() < max_entries {
            let chunk_len = usize::try_from(position.min(READ_CHUNK_BYTES as u64))
                .expect("transcript chunk length fits usize");
            position = position.saturating_sub(chunk_len as u64);
            file.seek(SeekFrom::Start(position))?;
            let mut chunk = vec![0; chunk_len];
            file.read_exact(&mut chunk)?;
            chunk.extend_from_slice(&prefix);
            let mut segments = chunk.split(|byte| *byte == b'\n').collect::<Vec<_>>();
            prefix = segments.remove(0).to_vec();
            for segment in segments.into_iter().rev() {
                if !segment.is_empty() {
                    lines.push(segment.to_vec());
                    if lines.len() == max_entries {
                        break;
                    }
                }
            }
        }
        if position == 0 && lines.len() < max_entries && !prefix.is_empty() {
            lines.push(prefix);
        }
        lines.reverse();
        lines
            .into_iter()
            .map(|line| {
                let text = String::from_utf8_lossy(&line);
                let entry = decode_archive_transcript_entry(&text)?;
                if entry.conversation_id != conversation_id {
                    return Err(TranscriptStoreError::invalid_state(
                        "transcript archive contains a foreign entry",
                    ));
                }
                Ok(entry)
            })
            .collect()
    }

    /// Reads the exact transcript suffix after a committed compaction boundary.
    /// Older archived rows are neither decoded nor rewritten; malformed suffix
    /// rows remain errors rather than silently losing required replay data.
    pub fn inspect_after_sequence(
        &self,
        conversation_id: &str,
        through_sequence: u64,
    ) -> Result<Vec<TranscriptEntry>> {
        let mut file = self.history_reader(conversation_id)?;
        let mut position = file.metadata()?.len();
        if position > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut terminator = [0];
            file.read_exact(&mut terminator)?;
            if terminator[0] != b'\n' {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript archive ends with an incomplete row",
                ));
            }
        }
        let mut prefix = Vec::new();
        let mut entries: Vec<TranscriptEntry> = Vec::new();
        let mut newer_sequence: Option<u64> = None;
        while position > 0 {
            let chunk_len = usize::try_from(position.min(64 * 1024))
                .expect("bounded transcript chunk fits usize");
            position -= chunk_len as u64;
            file.seek(SeekFrom::Start(position))?;
            let mut chunk = vec![0; chunk_len];
            file.read_exact(&mut chunk)?;
            chunk.extend_from_slice(&prefix);
            let mut segments = chunk.split(|byte| *byte == b'\n').collect::<Vec<_>>();
            prefix = segments.remove(0).to_vec();
            for segment in segments
                .into_iter()
                .rev()
                .filter(|segment| !segment.is_empty())
            {
                let entry = decode_archive_transcript_entry(&String::from_utf8_lossy(segment))?;
                if entry.conversation_id != conversation_id
                    || newer_sequence
                        .is_some_and(|newer| entry.sequence.checked_add(1) != Some(newer))
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "compaction transcript suffix has missing, reordered, or foreign entries",
                    ));
                }
                if entry.sequence <= through_sequence {
                    if entry.sequence != through_sequence
                        || entries.last().is_some_and(|oldest| {
                            oldest.sequence != through_sequence.saturating_add(1)
                        })
                    {
                        return Err(TranscriptStoreError::invalid_state(
                            "compaction transcript boundary is absent from the archive",
                        ));
                    }
                    entries.reverse();
                    return Ok(entries);
                }
                newer_sequence = Some(entry.sequence);
                entries.push(entry);
            }
        }
        if !prefix.is_empty() {
            let entry = decode_archive_transcript_entry(&String::from_utf8_lossy(&prefix))?;
            if entry.conversation_id != conversation_id
                || newer_sequence.is_some_and(|newer| entry.sequence.checked_add(1) != Some(newer))
            {
                return Err(TranscriptStoreError::invalid_state(
                    "compaction transcript suffix has missing, reordered, or foreign entries",
                ));
            }
            if entry.sequence > through_sequence {
                entries.push(entry);
            }
        }
        if entries
            .last()
            .is_some_and(|entry| entry.sequence != through_sequence.saturating_add(1))
        {
            return Err(TranscriptStoreError::invalid_state(
                "compaction transcript boundary is absent from the archive",
            ));
        }
        entries.reverse();
        Ok(entries)
    }

    /// Returns the next append sequence for one conversation.
    ///
    /// Allocation reads the last COMPLETE record instead of a bounded preview
    /// suffix: a single valid encoded record may legitimately exceed the
    /// context-preview byte window, and allocation must not inherit that budget.
    /// The final record is located with a fixed-size backward scan and only that
    /// record is decoded, so cost tracks the record rather than the preview
    /// window or the file.
    ///
    /// This lookup takes no lock of its own and is not an atomic sequence
    /// reservation: callers that already own the conversation lock get a
    /// coherent snapshot, while an unsynchronized caller keeps the pre-existing
    /// behaviour of observing whatever the durable file currently contains.
    pub fn next_sequence(&self, conversation_id: &str) -> Result<u64> {
        if let Some(next) = self.sealed_next_sequence(conversation_id)? {
            return Ok(next);
        }
        let mut file = self.history_reader(conversation_id)?;
        let length = file.metadata()?.len();
        if length == 0 {
            return Ok(1);
        }
        let record_start = self.last_complete_record_start(&mut file, length)?;
        let mut record = Vec::new();
        file.seek(SeekFrom::Start(record_start))?;
        file.read_to_end(&mut record)?;
        let text = std::str::from_utf8(&record).map_err(|_| {
            TranscriptStoreError::invalid_state("conversation transcript row is not valid UTF-8")
        })?;
        let entry = decode_archive_transcript_entry(text)?;
        if entry.conversation_id != conversation_id {
            return Err(TranscriptStoreError::invalid_state(
                "conversation transcript final row belongs to another conversation",
            ));
        }
        entry.sequence.checked_add(1).ok_or_else(|| {
            TranscriptStoreError::invalid_state("conversation transcript sequence exhausted")
        })
    }

    /// Returns the byte offset of the final newline-terminated record.
    ///
    /// Scans backwards in fixed-size chunks so locating the boundary never
    /// copies a growing prefix. A tail that is not newline-terminated is genuine
    /// corruption for a caller holding the lock, and unreadable framing for one
    /// that does not; both are reported rather than guessed.
    fn last_complete_record_start(&self, file: &mut std_fs::File, length: u64) -> Result<u64> {
        const CHUNK: u64 = 64 * 1024;
        file.seek(SeekFrom::Start(length - 1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            return Err(TranscriptStoreError::invalid_state(
                "conversation transcript tail is not newline-terminated",
            ));
        }
        let mut cursor = length - 1;
        while cursor > 0 {
            let start = cursor.saturating_sub(CHUNK);
            let mut buffer = vec![0u8; (cursor - start) as usize];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut buffer)?;
            if let Some(index) = buffer.iter().rposition(|byte| *byte == b'\n') {
                return Ok(start + index as u64 + 1);
            }
            cursor = start;
        }
        Ok(0)
    }

    /// Lists transcript-backed summaries for focused compatibility tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn list(&self) -> Result<Vec<ConversationSummary>> {
        catalog::transcript_summaries(self)
    }

    /// Lists transcript-backed and named zero-entry sessions as one durable view.
    #[cfg(any(test, feature = "test-support"))]
    pub fn saved_sessions(&self) -> Result<Vec<SavedAgentSession>> {
        let mut sessions = catalog::saved_sessions(self)?;
        self.attach_session_objective_titles(&mut sessions);
        Ok(sessions)
    }

    /// Builds one deterministic migration snapshot from retained session files.
    ///
    /// The root is enumerated once. Directory payloads take precedence over a
    /// duplicate legacy TSV, names are read once and overlaid last, and
    /// unrelated root entries are ignored. Presentation-only metadata is read
    /// as a stream so compressed history is never inflated into one allocation.
    pub(super) fn catalog_migration_candidates(&self) -> Result<Vec<CatalogCandidate>> {
        self.catalog_migration_candidates_with_initial_bindings(
            None,
            &mut BTreeMap::new(),
            &mut BTreeSet::new(),
        )
    }

    /// Runs the same import scan, recording decoder-origin failures only for
    /// exact Initial bindings or retained refusals. Other errors propagate.
    pub(super) fn catalog_migration_candidates_with_initial_bindings(
        &self,
        eligible: Option<&BTreeSet<&str>>,
        refusals: &mut BTreeMap<String, TranscriptStoreError>,
        deferred: &mut BTreeSet<String>,
    ) -> Result<Vec<CatalogCandidate>> {
        catalog::note_full_scan();
        let names = self.read_named_sessions_index()?;
        if !self.root.exists() {
            return names
                .values()
                .map(|named| self.named_only_catalog_candidate(named))
                .collect::<Result<Vec<_>>>();
        }

        let mut paths = std_fs::read_dir(&self.root)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        let mut candidates = BTreeMap::<String, CatalogCandidate>::new();

        for path in &paths {
            if !path.is_dir() {
                continue;
            }
            let Some(conversation_id) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if validate_conversation_id(conversation_id).is_err() {
                continue;
            }
            let has_transcript = path.join(SESSION_TRANSCRIPT_FILE_NAME).is_file();
            let has_presentation = path.join(SESSION_PRESENTATION_FILE_NAME).is_file()
                || path
                    .join(SESSION_PRESENTATION_COMPRESSED_FILE_NAME)
                    .is_file();
            let has_objective = self.user_objective(conversation_id)?.is_some();
            if !has_transcript && !has_presentation && !has_objective {
                continue;
            }
            let candidate = if !has_transcript && !has_presentation {
                self.objective_only_catalog_candidate(conversation_id, names.get(conversation_id))?
            } else {
                let result = self.catalog_candidate_for_payload(
                    conversation_id,
                    has_transcript,
                    has_presentation,
                    CatalogPayloadLayout::Directory,
                    names.get(conversation_id),
                );
                accept_catalog_import_candidate(
                    self,
                    result,
                    conversation_id,
                    eligible,
                    refusals,
                    deferred,
                )?
            };
            if let Some(candidate) = candidate {
                candidates.insert(conversation_id.to_string(), candidate);
            }
        }

        for path in &paths {
            if !path.is_file()
                || is_root_control_tsv_path(path)
                || path.extension().and_then(|extension| extension.to_str()) != Some("tsv")
            {
                continue;
            }
            let Some(conversation_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if candidates.contains_key(conversation_id)
                || refusals.contains_key(conversation_id)
                || deferred.contains(conversation_id)
                || validate_conversation_id(conversation_id).is_err()
            {
                continue;
            }
            let session_dir = self.session_dir_for(conversation_id)?;
            let has_presentation = session_dir.join(SESSION_PRESENTATION_FILE_NAME).is_file()
                || session_dir
                    .join(SESSION_PRESENTATION_COMPRESSED_FILE_NAME)
                    .is_file();
            let result = self.catalog_candidate_for_payload(
                conversation_id,
                true,
                has_presentation,
                CatalogPayloadLayout::LegacyTsv,
                names.get(conversation_id),
            );
            if let Some(candidate) = accept_catalog_import_candidate(
                self,
                result,
                conversation_id,
                eligible,
                refusals,
                deferred,
            )? {
                candidates.insert(conversation_id.to_string(), candidate);
            }
        }

        for path in &paths {
            if !path.is_dir() {
                continue;
            }
            let Some(conversation_id) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if candidates.contains_key(conversation_id)
                || refusals.contains_key(conversation_id)
                || deferred.contains(conversation_id)
                || validate_conversation_id(conversation_id).is_err()
            {
                continue;
            }
            let has_presentation = path.join(SESSION_PRESENTATION_FILE_NAME).is_file()
                || path
                    .join(SESSION_PRESENTATION_COMPRESSED_FILE_NAME)
                    .is_file();
            if !has_presentation {
                continue;
            }
            if let Some(candidate) = self.catalog_candidate_for_payload(
                conversation_id,
                false,
                true,
                CatalogPayloadLayout::Directory,
                names.get(conversation_id),
            )? {
                candidates.insert(conversation_id.to_string(), candidate);
            }
        }

        for candidate in archived_catalog_candidates(self)? {
            if refusals.contains_key(&candidate.summary.conversation_id)
                || deferred.contains(&candidate.summary.conversation_id)
            {
                continue;
            }
            candidates
                .entry(candidate.summary.conversation_id.clone())
                .or_insert(candidate);
        }

        for named in names.values() {
            if refusals.contains_key(&named.conversation_id)
                || deferred.contains(&named.conversation_id)
            {
                continue;
            }
            if let Some(candidate) = candidates.get_mut(&named.conversation_id) {
                candidate.name = Some(named.name.clone());
                candidate.named_at_unix_seconds = Some(named.named_at_unix_seconds);
                if candidate.summary.directory.is_none() {
                    candidate.summary.directory = named.directory.clone();
                }
                if candidate.summary.project_root.is_none() {
                    candidate.summary.project_root =
                        saved_session_project_root(candidate.summary.directory.as_deref());
                }
            } else {
                candidates.insert(
                    named.conversation_id.clone(),
                    self.named_only_catalog_candidate(named)?,
                );
            }
        }
        candidates
            .into_values()
            .map(|candidate| {
                self.is_unrestorable_legacy_subagent(&candidate.summary.conversation_id)
                    .map(|unrestorable| (!unrestorable).then_some(candidate))
            })
            .collect::<Result<Vec<_>>>()
            .map(|candidates| candidates.into_iter().flatten().collect())
    }

    /// Builds one candidate for a transcript-backed or presentation-only payload.
    fn catalog_candidate_for_payload(
        &self,
        conversation_id: &str,
        has_transcript: bool,
        has_presentation: bool,
        payload_layout: CatalogPayloadLayout,
        named: Option<&NamedAgentSession>,
    ) -> Result<Option<CatalogCandidate>> {
        if self.active_delete_pending(conversation_id)? {
            return Ok(None);
        }
        if self.is_unrestorable_legacy_subagent(conversation_id)? {
            return Ok(None);
        }
        let summary = if has_transcript {
            self.summary(conversation_id)?
        } else {
            self.presentation_migration_summary(conversation_id, named)?
        };
        let Some(mut summary) = summary else {
            return named
                .map(|named| self.named_only_catalog_candidate(named))
                .transpose();
        };
        if summary.directory.is_none() {
            summary.directory = named.and_then(|session| session.directory.clone());
        }
        if summary.project_root.is_none() {
            summary.project_root = saved_session_project_root(summary.directory.as_deref());
        }
        Ok(Some(CatalogCandidate {
            summary,
            name: named.map(|session| session.name.clone()),
            named_at_unix_seconds: named.map(|session| session.named_at_unix_seconds),
            name_preferred: named.map(|session| !session.ephemeral).unwrap_or(true),
            conversation_kind: self.conversation_kind(conversation_id)?,
            has_transcript,
            has_presentation,
            payload_layout,
            archived_at_unix_seconds: None,
            archive_compressed_bytes: None,
            archive_sha256: None,
        }))
    }

    /// Synthesizes one zero-entry catalog record from durable naming metadata.
    fn named_only_catalog_candidate(&self, named: &NamedAgentSession) -> Result<CatalogCandidate> {
        Ok(CatalogCandidate {
            summary: ConversationSummary {
                conversation_id: named.conversation_id.clone(),
                entries: 0,
                first_created_at_unix_seconds: named.named_at_unix_seconds,
                last_created_at_unix_seconds: named.named_at_unix_seconds,
                last_turn_id: String::new(),
                agent_id: String::new(),
                pane_id: String::new(),
                directory: named.directory.clone(),
                project_root: saved_session_project_root(named.directory.as_deref()),
                initial_prompt: None,
                latest_user_prompt: None,
            },
            name: Some(named.name.clone()),
            named_at_unix_seconds: Some(named.named_at_unix_seconds),
            name_preferred: !named.ephemeral,
            conversation_kind: self.conversation_kind(&named.conversation_id)?,
            has_transcript: false,
            has_presentation: false,
            payload_layout: CatalogPayloadLayout::Directory,
            archived_at_unix_seconds: None,
            archive_compressed_bytes: None,
            archive_sha256: None,
        })
    }

    /// Synthesizes a zero-entry catalog record from durable objective metadata.
    ///
    /// The objective remains exclusively in the metadata sidecar; the catalog
    /// records only the conversation identity and metadata modification time
    /// needed for lifecycle lookup and ordering.
    fn objective_only_catalog_candidate(
        &self,
        conversation_id: &str,
        named: Option<&NamedAgentSession>,
    ) -> Result<Option<CatalogCandidate>> {
        let metadata_path = self.conversation_metadata_path_for(conversation_id)?;
        let modified_at = metadata_path
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| {
                TranscriptStoreError::invalid_state(
                    "conversation metadata modification time predates Unix epoch",
                )
            })?
            .as_secs();
        Ok(Some(CatalogCandidate {
            summary: ConversationSummary {
                conversation_id: conversation_id.to_string(),
                entries: 0,
                first_created_at_unix_seconds: modified_at,
                last_created_at_unix_seconds: modified_at,
                last_turn_id: String::new(),
                agent_id: String::new(),
                pane_id: String::new(),
                directory: named.and_then(|session| session.directory.clone()),
                project_root: saved_session_project_root(
                    named.and_then(|session| session.directory.as_deref()),
                ),
                initial_prompt: None,
                latest_user_prompt: None,
            },
            name: named.map(|session| session.name.clone()),
            named_at_unix_seconds: named.map(|session| session.named_at_unix_seconds),
            name_preferred: named.map(|session| !session.ephemeral).unwrap_or(true),
            conversation_kind: self.conversation_kind(conversation_id)?,
            has_transcript: false,
            has_presentation: false,
            payload_layout: CatalogPayloadLayout::Directory,
            archived_at_unix_seconds: None,
            archive_compressed_bytes: None,
            archive_sha256: None,
        }))
    }

    /// Assigns or replaces the user-assigned display name for one conversation.
    ///
    /// An ephemeral name is still a real name for display, lookup, and title
    /// precedence; the flag only removes the row from the named-first picker
    /// ranking, and a later plain assignment promotes it back to durable.
    pub fn name_session(
        &self,
        conversation_id: &str,
        name: &str,
        named_at_unix_seconds: u64,
        directory: Option<String>,
        ephemeral: bool,
    ) -> Result<NamedAgentSession> {
        validate_conversation_id(conversation_id)?;
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        let name = validate_agent_session_name(name)?;
        let directory = directory
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let session = NamedAgentSession {
            conversation_id: conversation_id.to_string(),
            name,
            named_at_unix_seconds,
            directory,
            ephemeral,
        };
        let _lock = self.acquire_named_sessions_lock()?;
        let mut sessions = self.read_named_sessions_index()?;
        sessions.insert(conversation_id.to_string(), session.clone());
        self.write_named_sessions_index(&sessions)?;
        self.update_archived_session_name(
            conversation_id,
            Some((&session.name, named_at_unix_seconds)),
        )?;
        self.upsert_catalog_from_files(conversation_id, None)?;
        catalog::set_name(
            self,
            conversation_id,
            &session.name,
            named_at_unix_seconds,
            !session.ephemeral,
        )?;
        Ok(session)
    }

    /// Removes one durable conversation name without deleting conversation data.
    ///
    /// Returns true when a name existed and false when the conversation was
    /// already unnamed.
    pub fn clear_session_name(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        let removed = self.remove_named_session(conversation_id)?;
        if removed {
            self.update_archived_session_name(conversation_id, None)?;
        }
        if removed && self.upsert_catalog_from_files(conversation_id, None)? {
            catalog::clear_name(self, conversation_id)?;
        }
        Ok(removed)
    }

    /// Loads one durable name record when the conversation has been named.
    #[cfg(any(test, feature = "test-support"))]
    pub fn named_session(&self, conversation_id: &str) -> Result<Option<NamedAgentSession>> {
        validate_conversation_id(conversation_id)?;
        Ok(self.read_named_sessions_index()?.remove(conversation_id))
    }

    /// Lists durable name records in conversation-id order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn named_sessions(&self) -> Result<Vec<NamedAgentSession>> {
        Ok(self.read_named_sessions_index()?.into_values().collect())
    }

    /// Loads bounded summary metadata for one saved conversation.
    ///
    /// New transcript appends maintain a sidecar summary. Legacy sessions fall
    /// back to decoding the first complete transcript row and a bounded tail so
    /// list/latest paths avoid whole-transcript decoding.
    pub fn summary(&self, conversation_id: &str) -> Result<Option<ConversationSummary>> {
        validate_conversation_id(conversation_id)?;
        if let Some(summary) = self.read_summary_sidecar(conversation_id)? {
            return Ok(Some(summary));
        }
        if let Some(summary) = self.legacy_bounded_summary(conversation_id)? {
            return Ok(Some(summary));
        }
        self.empty_compaction_summary(conversation_id)
    }

    /// Describes a genuine empty archive with a complete zero-boundary epoch.
    /// Discovery uses durable projection activity time, never an invented raw
    /// message, prompt or turn. Missing/corrupt required authority remains an
    /// error; ordinary empty files without compaction context stay undiscovered.
    fn empty_compaction_summary(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationSummary>> {
        let archive = self.existing_transcript_path_for(conversation_id)?;
        if !archive.is_file() || archive.metadata()?.len() != 0 {
            return Ok(None);
        }
        if !self.has_empty_replay_discovery(conversation_id)? {
            let Some(epoch) = self.read_compaction_epoch_unmigrated(conversation_id)? else {
                return Ok(None);
            };
            if epoch.through_sequence != 0 {
                return Err(TranscriptStoreError::invalid_state(
                    "empty archive has a nonempty compaction boundary",
                ));
            }
        }
        if !self.compaction_epoch_marker_is_committed(conversation_id)? {
            return Err(TranscriptStoreError::invalid_state(
                "empty compaction projection is not fully committed",
            ));
        }
        let modified = self
            .session_dir_for(conversation_id)?
            .join(COMPACTION_EPOCH_FILE_NAME)
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| {
                TranscriptStoreError::invalid_state(
                    "empty compaction projection time predates Unix epoch",
                )
            })?
            .as_secs();
        Ok(Some(ConversationSummary {
            conversation_id: conversation_id.into(),
            entries: 0,
            first_created_at_unix_seconds: modified,
            last_created_at_unix_seconds: modified,
            last_turn_id: String::new(),
            agent_id: String::new(),
            pane_id: String::new(),
            directory: None,
            project_root: None,
            initial_prompt: None,
            latest_user_prompt: None,
        }))
    }

    /// Returns the durable active agent-session metadata file for tests.
    ///
    /// Restored-snapshot degradation tests seed malformed durable state through
    /// this accessor instead of duplicating the on-disk layout.
    #[cfg(any(test, feature = "test-support"))]
    pub fn agent_session_metadata_path_for_tests(&self) -> PathBuf {
        self.agent_session_metadata_path()
    }

    /// Persists immutable identities/catalogs with the active binding checkpoint.
    /// Sorted conversation locks remain owned through capture, commit and rollback,
    /// so another writer cannot have its committed identity erased by restoration.
    /// Every successfully changed sidecar is restored after failure; rollback
    /// errors are accumulated rather than abandoning other recoverable records.
    pub fn save_agent_session_metadata_checkpoint(
        &self,
        mezzanine_session_id: &str,
        records: &[AgentSessionMetadata],
    ) -> Result<usize> {
        self.save_agent_session_metadata_checkpoint_checked(mezzanine_session_id, records, None)
    }

    /// Compound publication optionally fenced by the exact native startup source.
    /// The comparison holds the same session lock as all sidecar/checkpoint writes.
    pub fn save_agent_session_metadata_checkpoint_checked(
        &self,
        mezzanine_session_id: &str,
        records: &[AgentSessionMetadata],
        native_origin: Option<&super::active_metadata::NativeMetadataOrigin>,
    ) -> Result<usize> {
        self.save_agent_session_metadata_checkpoint_inner(
            mezzanine_session_id,
            records,
            native_origin,
            &Default::default(),
        )
    }

    /// Publishes the full checkpoint in order without recovering or modifying
    /// any conversation history named by the caller's folded quarantine set.
    /// Refuses the checkpoint if a protected sidecar needs to change or its
    /// original lock cannot be acquired without waiting.
    pub fn save_agent_session_metadata_checkpoint_preserving_history(
        &self,
        mezzanine_session_id: &str,
        records: &[AgentSessionMetadata],
        protected: &std::collections::BTreeSet<String>,
    ) -> Result<usize> {
        self.save_agent_session_metadata_checkpoint_inner(
            mezzanine_session_id,
            records,
            None,
            protected,
        )
    }

    fn save_agent_session_metadata_checkpoint_inner(
        &self,
        mezzanine_session_id: &str,
        records: &[AgentSessionMetadata],
        native_origin: Option<&super::active_metadata::NativeMetadataOrigin>,
        protected: &std::collections::BTreeSet<String>,
    ) -> Result<usize> {
        let preserves_history = |id: &str| protected.contains(&id.to_ascii_lowercase());
        let ids = records
            .iter()
            .map(|record| record.conversation_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let _locks = ids
            .iter()
            .map(|id| {
                if preserves_history(id) {
                    self.try_acquire_conversation_lock_without_recovery(id)
                } else {
                    self.acquire_conversation_lock(id)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let _metadata_lock = self.lock_agent_session_metadata(mezzanine_session_id)?;
        if let Some(origin) = native_origin {
            origin.revalidate_locked(self, mezzanine_session_id)?;
        }
        let mut changed = Vec::<(String, PathBuf, Option<Vec<u8>>)>::new();
        let mut checkpoint_published = false;
        let commit = (|| -> Result<usize> {
            for record in records {
                record.validate()?;
                let mut metadata =
                    self.read_conversation_metadata_locked(&record.conversation_id)?;
                let mut update = false;
                if let Some(actions) = &record.allowed_actions {
                    match &metadata.allowed_actions {
                        Some(current) if current != actions => {
                            return Err(TranscriptStoreError::invalid_state(
                                "conversation action catalog cannot be overwritten after capture",
                            ));
                        }
                        None => {
                            metadata.allowed_actions = Some(actions.clone());
                            update = true;
                        }
                        Some(_) => {}
                    }
                }
                if let Some(name) = &record.primary_display_name {
                    match &metadata.primary_display_name {
                        Some(current) if current != name => {
                            return Err(TranscriptStoreError::invalid_state(
                                "primary agent identity cannot be overwritten",
                            ));
                        }
                        None => {
                            metadata.primary_display_name = Some(name.clone());
                            update = true;
                        }
                        Some(_) => {}
                    }
                }
                if update {
                    if preserves_history(&record.conversation_id) {
                        return Err(TranscriptStoreError::invalid_state(
                            "active binding checkpoint requires a quarantined conversation sidecar update",
                        ));
                    }
                    validate_conversation_metadata_contract(&metadata)?;
                    let path = self.conversation_metadata_path_for(&record.conversation_id)?;
                    let previous = match std_fs::read(&path) {
                        Ok(bytes) => Some(bytes),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => return Err(error.into()),
                    };
                    self.write_conversation_metadata_locked(&record.conversation_id, &metadata)?;
                    changed.push((record.conversation_id.clone(), path, previous));
                }
            }
            self.save_agent_session_metadata_locked(
                mezzanine_session_id,
                records,
                native_origin.is_some(),
            )
            .map_err(|failure| {
                checkpoint_published = failure.published;
                failure.error
            })
        })();
        if let Err(error) = commit {
            if checkpoint_published {
                // The new binding checkpoint can already be authoritative.
                // Keep its immutable sidecar captures consistent instead of
                // rolling them back after a directory-sync uncertainty.
                return Err(TranscriptStoreError::new(
                    error.kind(),
                    format!(
                        "active binding checkpoint published but durability is uncertain; sidecar captures retained: {error}"
                    ),
                ));
            }
            let mut failures = Vec::new();
            for (id, path, previous) in changed.iter().rev() {
                if let Err(rollback) = self.restore_conversation_metadata_snapshot_locked(
                    id,
                    path,
                    previous.as_deref(),
                ) {
                    failures.push(format!("{id}: {rollback}"));
                }
            }
            if !failures.is_empty() {
                return Err(TranscriptStoreError::new(
                    error.kind(),
                    format!(
                        "checkpoint failed: {error}; sidecar rollback incomplete: {}",
                        failures.join("; ")
                    ),
                ));
            }
            return Err(error);
        }
        Ok(records.len())
    }

    /// Deletes a conversation transcript.
    ///
    /// Returns true when a file was removed and false when the conversation was
    /// already absent.
    pub fn delete(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        let _conversation_lock = self.acquire_conversation_lock(conversation_id)?;
        self.delete_locked(conversation_id)
    }

    /// Deletes one conversation while its per-conversation lock is held.
    fn delete_locked(&self, conversation_id: &str) -> Result<bool> {
        self.write_archive_recovery_journal(
            conversation_id,
            ArchiveRecoveryOperation::DeleteActive,
            CatalogPayloadLayout::Directory,
        )?;
        let session_dir = self.session_dir_for(conversation_id)?;
        let removed_directory = if session_dir.exists() {
            std_fs::remove_dir_all(session_dir)?;
            true
        } else {
            false
        };
        let legacy_path = self.legacy_transcript_path_for(conversation_id)?;
        let removed_legacy = if legacy_path.exists() {
            std_fs::remove_file(legacy_path)?;
            true
        } else {
            false
        };
        let removed_name = self.remove_named_session(conversation_id)?;
        // The objective title mirror is a display cache: a missing or unreadable
        // index must never fail a conversation delete.
        let _ = self.remove_session_objective_mirror(conversation_id);
        // The generated-title sidecar is the same kind of cache, pruned for the
        // same reason and with the same best-effort failure rule.
        let _ = self.remove_session_title_mirror(conversation_id);
        // A title worker that started before this delete can still settle
        // afterwards, so the deletion is remembered until this handle is dropped.
        self.note_session_title_mirror_deleted(conversation_id);
        catalog::delete(self, conversation_id)?;
        self.retire_deleted_startup_refusal_locked(conversation_id)?;
        self.mark_active_delete_journal_committed(conversation_id)?;
        // Payload and catalog deletion have committed. Startup replay can
        // safely finish a retained journal, so cleanup must not fail delete.
        let _ = self.remove_archive_recovery_journal(conversation_id);
        Ok(removed_directory || removed_legacy || removed_name)
    }

    /// Forks an existing conversation into a new conversation id.
    ///
    /// Returns a conflict error when the target already exists and an invalid
    /// state error when the source has no entries or required history is invalid.
    /// Deterministically ordered conversation locks fence cooperating writers
    /// through capture, target publication and compensation. The source is never
    /// modified, including when committed terminal witnesses await publication.
    /// This does not claim atomicity against arbitrary external file writers.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fork(
        &self,
        source_conversation_id: &str,
        target_conversation_id: &str,
        created_at_unix_seconds: u64,
    ) -> Result<ConversationSummary> {
        let publication = self.fork_owned(
            source_conversation_id,
            target_conversation_id,
            created_at_unix_seconds,
        )?;
        publication.release_adoption_lease()?;
        Ok(publication.summary)
    }

    /// Publishes a fork and captures its generation while mutation ownership is
    /// still held. Deferred pane adoption retains this receipt for compensation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fork_owned(
        &self,
        source_conversation_id: &str,
        target_conversation_id: &str,
        created_at_unix_seconds: u64,
    ) -> Result<ForkPublication> {
        self.fork_owned_cancellable(
            source_conversation_id,
            target_conversation_id,
            created_at_unix_seconds,
            &[],
            0,
        )
    }

    /// Publishes through the identical transaction with cancellation observed at
    /// ownership acquisition and between archive rows. Already-published work
    /// still has a sole receipt owner and must settle through adoption/cleanup.
    pub fn fork_owned_cancellable(
        &self,
        source_conversation_id: &str,
        target_conversation_id: &str,
        created_at_unix_seconds: u64,
        cancelled: &[&std::sync::atomic::AtomicBool],
        minimum_source_entries: u64,
    ) -> Result<ForkPublication> {
        validate_conversation_id(source_conversation_id)?;
        validate_conversation_id(target_conversation_id)?;
        if source_conversation_id == target_conversation_id {
            return Err(TranscriptStoreError::conflict(
                "target conversation already exists",
            ));
        }
        let mut ids = [source_conversation_id, target_conversation_id];
        ids.sort_unstable();
        let mut conversation_locks = ids
            .into_iter()
            .map(|id| {
                if cancelled.is_empty() {
                    self.acquire_conversation_lock(id)
                } else {
                    self.acquire_fork_conversation_lock(id, cancelled)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        // Accepted rows can own chronology before any archive/catalog exists.
        // Both identities are locked, so receipt admission/retirement cannot
        // race this fence. Settlement belongs to the existing persistence owner.
        self.ensure_fork_receipts_settled(source_conversation_id, target_conversation_id)?;
        self.check_fork_target_available_locked(target_conversation_id)?;
        if self.active_delete_pending(source_conversation_id)? {
            return Err(TranscriptStoreError::invalid_state(
                "source conversation publication or deletion is incomplete",
            ));
        }
        self.check_replay_compatibility_locked(source_conversation_id)?;
        self.validate_terminal_compaction_handoffs_locked(source_conversation_id)?;
        let entries = self.inspect_validated_transcript(source_conversation_id)?;
        if (entries.len() as u64) < minimum_source_entries {
            return Err(TranscriptStoreError::conflict(
                "saved fork archive does not cover accepted source chronology",
            ));
        }
        let replay_copy = self.prepare_replay_copy_locked(
            source_conversation_id,
            target_conversation_id,
            &entries,
        )?;
        if entries.is_empty() && replay_copy.is_none() {
            return Err(TranscriptStoreError::invalid_state(
                "source conversation has no entries",
            ));
        }
        let epoch = if replay_copy.is_some() {
            None
        } else {
            self.compaction_epoch_locked(source_conversation_id)?
        };
        let row_origins = self.transcript_row_origins_locked(source_conversation_id, &entries)?;
        let row_records =
            self.transcript_row_records_locked(source_conversation_id, &row_origins)?;
        let stable_baseline = self
            .initial_row_accounting_locked(source_conversation_id)?
            .and_then(|accounting| accounting.stable_records().map(Vec::from));
        self.require_no_pending_presentation_append_locked(source_conversation_id)?;
        let presentations = self.inspect_presentation_unlocked(source_conversation_id)?;
        let fallback_source = if presentations.is_empty() && !entries.is_empty() {
            Some((
                super::fallback::Source::from_records(&entries)?.encode()?,
                entries[0].pane_id.clone(),
            ))
        } else {
            None
        };
        let fork_result = (|| {
            // The existing active-delete journal owns compensation until all
            // target payloads and its authoritative projection are durable.
            self.begin_fork_publication(target_conversation_id)?;
            // Reuse the checked row allocation for the actual target image.
            // Its complete shape also qualifies an inherited stable baseline.
            let mut copied_entries = entries;
            for forked in &mut copied_entries {
                if cancelled
                    .iter()
                    .any(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "saved fork worker cancelled during publication",
                    ));
                }
                forked.conversation_id = target_conversation_id.to_string();
                forked.created_at_unix_seconds = created_at_unix_seconds;
                if forked.role == mez_agent::transcript::TranscriptRole::System
                    && let Some(content) =
                        super::compaction_handoff::TerminalCompactionHandoff::fork_content(
                            &forked.content,
                            source_conversation_id,
                            target_conversation_id,
                            epoch.as_ref(),
                        )?
                {
                    forked.content = content;
                }
                forked.validate()?;
                self.append_one_locked(forked)?;
            }
            if stable_baseline.is_some() {
                let accounting =
                    super::InitialTranscriptRowAccounting::new(row_origins, row_records)
                        .with_stable_records(stable_baseline)?;
                self.publish_initial_row_accounting_locked(
                    target_conversation_id,
                    &copied_entries,
                    &accounting,
                )?;
            } else {
                self.install_fork_row_origins_locked(target_conversation_id, &row_origins)?;
                self.copy_fork_row_records_locked(target_conversation_id, &row_records)?;
            }
            // Transcript creation time remains fork-local. Only a genuinely
            // transcript-only source needs original bounded record evidence in
            // the existing presentation channel; later forks copy it unchanged.
            if let Some((source, fallback_pane)) = fallback_source {
                self.append_presentation_locked(
                    &AgentPresentationEntry {
                        conversation_id: target_conversation_id.to_string(),
                        sequence: 1,
                        created_at_unix_seconds,
                        presentation: None,
                        pane_id: fallback_pane,
                        turn_id: None,
                        // This source-only record has no sampled terminal geometry.
                        // The nonzero encoding placeholder is never replay authority.
                        terminal_width: 1,
                        style_names: vec!["assistant".to_string()],
                        display_lines: vec!["Resumed Agent Session".to_string()],
                        copy_lines: Vec::new(),
                        ansi_text: None,
                        source_text: Some(source),
                        source_content_type: Some(super::fallback::CONTENT_TYPE.to_string()),
                    },
                    false,
                )?;
            }
            for presentation in presentations {
                let mut forked = AgentPresentationEntry {
                    conversation_id: target_conversation_id.to_string(),
                    created_at_unix_seconds,
                    ..presentation
                };
                if forked.source_content_type.as_deref()
                    == Some(super::activity::ACTIVITY_CONTENT_TYPE)
                {
                    let mut activity = super::activity::ActivitySource::decode(
                        forked.source_text.as_deref().unwrap_or_default(),
                    )?;
                    activity.conversation_id = target_conversation_id.to_string();
                    forked.source_text = Some(activity.encode()?);
                }
                if forked.source_content_type.as_deref() == Some(super::steering::CONTENT_TYPE) {
                    let mut source = super::steering::Source::decode(
                        forked.source_text.as_deref().unwrap_or_default(),
                    )?;
                    source.conversation_id = target_conversation_id.to_string();
                    forked.source_text = Some(source.encode()?);
                }
                self.append_presentation_locked(&forked, false)?;
            }
            self.prepare_legacy_presentation_locked(target_conversation_id)?;
            if let Some(copy) = replay_copy {
                self.publish_replay_copy_locked(copy, &copied_entries, cancelled)?;
            } else if let Some(mut epoch) = epoch {
                epoch.retarget_summary_records(target_conversation_id)?;
                // Complete rows have qualified initial accounting. Reuse that
                // allocation for selective proof instead of cloning raw source.
                copied_entries.retain(|row| {
                    epoch.ranges.iter().any(|range| {
                        (range.first_sequence..=range.through_sequence).contains(&row.sequence)
                    })
                });
                self.save_compaction_projection_locked(epoch, Some(&copied_entries), Some(&None))?;
            }
            // Reconcile only the new target. The existing owner validates the
            // translated baseline and exact copied occurrence payloads; it never
            // reconstructs summaries or executes historical actions.
            self.validate_terminal_compaction_handoffs_locked(target_conversation_id)?;
            self.complete_fork_publication(target_conversation_id)?;
            self.upsert_catalog_from_files(target_conversation_id, None)?;
            let summary = self
                .saved_session(target_conversation_id)?
                .map(|session| session.summary)
                .ok_or_else(|| {
                    TranscriptStoreError::invalid_state("forked conversation summary missing")
                })?;
            let directory = Arc::new(std_fs::File::open(
                self.session_dir_path(target_conversation_id)?,
            )?);
            Ok(ForkPublication {
                summary,
                directory,
                lease: Arc::new(Mutex::new(None)),
            })
        })();
        if let Err(error) = fork_result {
            return match self.compensate_failed_fork_locked(target_conversation_id) {
                Ok(_) => Err(error),
                Err(cleanup_error) => Err(TranscriptStoreError::new(
                    error.kind(),
                    format!(
                        "conversation fork failed: {error}; target cleanup failed: {cleanup_error}"
                    ),
                )),
            };
        }
        let publication = fork_result?;
        let target_index = usize::from(ids[0] != target_conversation_id);
        *publication
            .lease
            .lock()
            .map_err(|_| TranscriptStoreError::invalid_state("fork lease poisoned"))? =
            Some(conversation_locks.remove(target_index));
        Ok(publication)
    }

    /// Compensates only the generation created by this fork. A missing or replaced
    /// target is retained without modifying its catalog, recovery intent or name.
    /// Callers must independently prove that no live pane still needs this data.
    pub fn compensate_fork_publication(&self, publication: &ForkPublication) -> Result<bool> {
        let id = &publication.summary.conversation_id;
        let lease = publication
            .lease
            .lock()
            .map_err(|_| TranscriptStoreError::invalid_state("fork lease poisoned"))?;
        let _lock = if lease.is_none() {
            Some(self.acquire_conversation_lock(id)?)
        } else {
            None
        };
        let current = match std_fs::symlink_metadata(self.session_dir_path(id)?) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let owned = publication.directory.metadata()?;
        if !current.is_dir() || (current.dev(), current.ino()) != (owned.dev(), owned.ino()) {
            return Ok(false);
        }
        // This target has not been adopted anywhere: the retained lease fences
        // every cooperating resume. Preserve a restart owner if deletion fails.
        self.begin_fork_publication(id)?;
        self.compensate_failed_fork_locked(id)
    }

    /// Removes only the freshly owned target under its existing mutation lock.
    /// A failed compensation leaves the durable intent for restart recovery.
    fn compensate_failed_fork_locked(&self, conversation_id: &str) -> Result<bool> {
        #[cfg(any(test, feature = "test-support"))]
        if self.fail_fork_cleanup.swap(false, Ordering::SeqCst) {
            return Err(TranscriptStoreError::invalid_state(
                "injected fork target cleanup failure",
            ));
        }
        self.delete_locked(conversation_id)
    }

    /// Appends one submitted agent prompt to the bounded shared history file.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_prompt_history(&self, conversation_id: &str, prompt: &str) -> Result<bool> {
        self.append_structured_prompt_history(
            conversation_id,
            &ReadlineHistoryEntry::literal(prompt),
        )
    }

    /// Appends one submitted agent prompt together with collapsed-paste provenance.
    pub fn append_structured_prompt_history(
        &self,
        conversation_id: &str,
        prompt: &ReadlineHistoryEntry,
    ) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        if prompt.text.trim().is_empty()
            || prompt.text.len() > mez_mux::readline::MAX_READLINE_HISTORY_ENTRY_BYTES
            || !prompt.is_valid()
        {
            return Ok(false);
        }
        self.ensure_store_dir()?;
        history::append(&self.root, history::HistoryScope::Agent, prompt)
    }

    /// Appends one submitted primary command prompt to its bounded shared
    /// history file.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_command_prompt_history(&self, command: &str) -> Result<bool> {
        self.append_structured_command_prompt_history(&ReadlineHistoryEntry::literal(command))
    }

    /// Appends one command prompt together with collapsed-paste provenance.
    pub fn append_structured_command_prompt_history(
        &self,
        command: &ReadlineHistoryEntry,
    ) -> Result<bool> {
        if command.text.trim().is_empty()
            || command.text.len() > mez_mux::readline::MAX_READLINE_HISTORY_ENTRY_BYTES
            || !command.is_valid()
        {
            return Ok(false);
        }
        self.ensure_store_dir()?;
        history::append(&self.root, history::HistoryScope::Command, command)
    }

    /// Appends one submitted agent prompt through Tokio filesystem I/O.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn append_prompt_history_async(
        &self,
        conversation_id: &str,
        prompt: &str,
    ) -> Result<bool> {
        self.append_structured_prompt_history_async(
            conversation_id,
            ReadlineHistoryEntry::literal(prompt),
        )
        .await
    }

    /// Appends one structured agent prompt through Tokio filesystem I/O.
    pub async fn append_structured_prompt_history_async(
        &self,
        conversation_id: &str,
        prompt: ReadlineHistoryEntry,
    ) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        if prompt.text.trim().is_empty() {
            return Ok(false);
        }
        let store = self.clone();
        let conversation_id = conversation_id.to_string();
        tokio::task::spawn_blocking(move || {
            store.append_structured_prompt_history(&conversation_id, &prompt)
        })
        .await
        .map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "prompt-history persistence task failed: {error}"
            ))
        })?
    }

    /// Appends one submitted primary command prompt through Tokio filesystem
    /// I/O.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn append_command_prompt_history_async(&self, command: &str) -> Result<bool> {
        self.append_structured_command_prompt_history_async(ReadlineHistoryEntry::literal(command))
            .await
    }

    /// Appends one structured command prompt through Tokio filesystem I/O.
    pub async fn append_structured_command_prompt_history_async(
        &self,
        command: ReadlineHistoryEntry,
    ) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.append_structured_command_prompt_history(&command)
        })
        .await
        .map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "prompt-history persistence task failed: {error}"
            ))
        })?
    }

    /// Reads bounded submitted prompt history shared by all conversations.
    pub fn prompt_history(&self, conversation_id: &str) -> Result<Vec<String>> {
        Ok(self
            .structured_prompt_history(conversation_id)?
            .into_iter()
            .map(|entry| entry.text)
            .collect())
    }

    /// Reads bounded prompt history with collapsed-paste provenance.
    pub fn structured_prompt_history(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ReadlineHistoryEntry>> {
        validate_conversation_id(conversation_id)?;
        history::read(&self.root, history::HistoryScope::Agent)
    }

    /// Reads bounded submitted primary command prompt history.
    #[cfg(any(test, feature = "test-support"))]
    pub fn command_prompt_history(&self) -> Result<Vec<String>> {
        Ok(self
            .structured_command_prompt_history()?
            .into_iter()
            .map(|entry| entry.text)
            .collect())
    }

    /// Reads command prompt history with collapsed-paste provenance.
    pub fn structured_command_prompt_history(&self) -> Result<Vec<ReadlineHistoryEntry>> {
        history::read(&self.root, history::HistoryScope::Command)
    }

    /// Reads bounded submitted primary command prompt history through Tokio
    /// filesystem I/O.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn command_prompt_history_async(&self) -> Result<Vec<String>> {
        Ok(self
            .structured_command_prompt_history_async()
            .await?
            .into_iter()
            .map(|entry| entry.text)
            .collect())
    }

    /// Reads structured command prompt history through Tokio filesystem I/O.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn structured_command_prompt_history_async(
        &self,
    ) -> Result<Vec<ReadlineHistoryEntry>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.structured_command_prompt_history())
            .await
            .map_err(|error| {
                TranscriptStoreError::invalid_state(format!(
                    "prompt-history read task failed: {error}"
                ))
            })?
    }

    /// Returns the durable prompt-history store path after validating the caller.
    ///
    /// Both prompt histories share one database, so this is the store the
    /// persistence reports name rather than a per-conversation file.
    pub fn prompt_history_file(&self, conversation_id: &str) -> Result<PathBuf> {
        validate_conversation_id(conversation_id)?;
        Ok(history::database_path(&self.root))
    }

    /// Returns the durable command prompt history store path.
    pub fn command_prompt_history_file(&self) -> PathBuf {
        history::database_path(&self.root)
    }

    /// Renders both prompt histories in their legacy TSV shape without creating
    /// or migrating the store.
    pub fn export_prompt_history_tsv_read_only(&self) -> Result<Option<String>> {
        history::export_tsv_read_only(&self.root)
    }

    /// Returns the read-only legacy shared active metadata import path.
    /// New checkpoints use `agent_session_metadata_checkpoint_file` instead.
    pub fn agent_session_metadata_file(&self) -> PathBuf {
        self.agent_session_metadata_path()
    }

    /// Returns the directory for one persisted agent session.
    #[cfg(any(test, feature = "test-support"))]
    pub fn session_dir(&self, conversation_id: &str) -> Result<PathBuf> {
        self.session_dir_for(conversation_id)
    }

    /// Returns the transcript path for one persisted agent session.
    pub fn transcript_path(&self, conversation_id: &str) -> Result<PathBuf> {
        self.transcript_path_for(conversation_id)
    }

    /// Returns the presentation path for one persisted agent session.
    pub fn presentation_path(&self, conversation_id: &str) -> Result<PathBuf> {
        self.presentation_path_for(conversation_id)
    }

    /// Returns the compressed presentation-history path for one persisted agent session.
    #[cfg(any(test, feature = "test-support"))]
    pub fn presentation_compressed_path(&self, conversation_id: &str) -> Result<PathBuf> {
        self.presentation_compressed_path_for(conversation_id)
    }

    /// Updates the per-conversation summary sidecar after one transcript append.
    fn update_summary_after_append(&self, entry: &TranscriptEntry) -> Result<()> {
        let mut summary = match self.read_summary_sidecar(&entry.conversation_id)? {
            Some(summary) => summary,
            None => self
                .legacy_bounded_summary(&entry.conversation_id)?
                .unwrap_or_else(|| {
                    summarize_conversation(vec![entry.clone()])
                        .expect("single valid transcript entry summarizes")
                }),
        };
        summary.conversation_id = entry.conversation_id.clone();
        summary.entries = usize::try_from(entry.sequence).unwrap_or(usize::MAX);
        if summary.first_created_at_unix_seconds == 0 {
            summary.first_created_at_unix_seconds = entry.created_at_unix_seconds;
        }
        summary.last_created_at_unix_seconds = entry.created_at_unix_seconds;
        summary.last_turn_id = entry.turn_id.clone();
        summary.agent_id = entry.agent_id.clone();
        summary.pane_id = entry.pane_id.clone();
        if summary.directory.is_none() {
            summary.directory = transcript_entry_directory(entry);
        }
        if summary.project_root.is_none() {
            summary.project_root = saved_session_project_root(summary.directory.as_deref());
        }
        if let Some(content) = transcript_entry_user_content(entry) {
            let preview = bounded_summary_text(&content, 120);
            if summary.initial_prompt.is_none() {
                summary.initial_prompt = Some(preview.clone());
            }
            summary.latest_user_prompt = Some(preview);
        }
        self.write_summary_sidecar(&summary)
    }

    /// Refuses pre-existing aliases before an ordinary append can change RAW.
    /// The writer independently checks the opened leaf before truncation.
    pub(super) fn check_ordinary_summary_destination(&self, conversation_id: &str) -> Result<()> {
        let path = self
            .session_dir_for(conversation_id)?
            .join(SESSION_SUMMARY_FILE_NAME);
        match std_fs::symlink_metadata(path) {
            Ok(metadata) => Self::check_summary_file(&metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn check_summary_file(metadata: &std_fs::Metadata) -> Result<()> {
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(TranscriptStoreError::conflict(
                "transcript summary requires a regular file with exactly one link",
            ));
        }
        Ok(())
    }

    /// Uses the actual checked summary descriptor, not a second open of its
    /// pathname. The caller's lease still owns the parent namespace contract.
    fn open_checked_summary(path: &Path, options: &mut OpenOptions) -> Result<std_fs::File> {
        let file = match options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::EISDIR)) => {
                return Err(TranscriptStoreError::conflict(
                    "transcript summary path is not a regular file",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        Self::check_summary_file(&file.metadata()?)?;
        Ok(file)
    }

    /// Writes one summary sidecar for saved-session listing and latest lookup.
    fn write_summary_sidecar(&self, summary: &ConversationSummary) -> Result<()> {
        let session_dir = self.ensure_session_dir(&summary.conversation_id)?;
        let path = session_dir.join(SESSION_SUMMARY_FILE_NAME);
        let encoded = encode_conversation_summary(summary);
        let mut file = Self::open_checked_summary(
            &path,
            OpenOptions::new().create(true).write(true).mode(0o600),
        )?;
        file.set_len(0)?;
        file.write_all(encoded.as_bytes())?;
        file.write_all(b"\n")?;
        file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        Ok(())
    }

    /// Reads one summary sidecar when present.
    pub(super) fn read_summary_sidecar(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationSummary>> {
        let path = self
            .session_dir_for(conversation_id)?
            .join(SESSION_SUMMARY_FILE_NAME);
        let mut file = match Self::open_checked_summary(&path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut data = String::new();
        file.read_to_string(&mut data).map_err(|error| {
            let invalid_data = error.kind() == std::io::ErrorKind::InvalidData;
            let error = TranscriptStoreError::from(error);
            if invalid_data {
                error.mark_summary_decode()
            } else {
                error
            }
        })?;
        let Some(line) = data.lines().find(|line| !line.trim().is_empty()) else {
            return Ok(None);
        };
        decode_conversation_summary(line)
            .map(Some)
            .map_err(TranscriptStoreError::mark_summary_decode)
    }

    /// Builds a summary for older conversations without decoding the whole file.
    fn legacy_bounded_summary(&self, conversation_id: &str) -> Result<Option<ConversationSummary>> {
        let path = self.existing_transcript_path_for(conversation_id)?;
        if !path.exists() {
            return Ok(None);
        }
        let prefix = self.inspect_initial(conversation_id, DEFAULT_TRANSCRIPT_TAIL_READ_BYTES)?;
        let first = prefix.first();
        let tail = self.inspect_recent_raw(
            conversation_id,
            64,
            DEFAULT_TRANSCRIPT_TAIL_READ_BYTES,
            true,
        )?;
        let Some(last) = tail.last().or(first) else {
            return Ok(None);
        };
        let first_entry = first.unwrap_or(last);
        let mut directory = first.and_then(transcript_entry_directory);
        for entry in &tail {
            if directory.is_none() {
                directory = transcript_entry_directory(entry);
            }
        }
        let initial_prompt = prefix
            .iter()
            .find_map(transcript_entry_user_content)
            .map(|content| bounded_summary_text(&content, 120));
        let latest_user_prompt = tail
            .iter()
            .rev()
            .find_map(transcript_entry_user_content)
            .map(|content| bounded_summary_text(&content, 120))
            .or_else(|| initial_prompt.clone());
        Ok(Some(ConversationSummary {
            conversation_id: conversation_id.to_string(),
            entries: usize::try_from(last.sequence).unwrap_or(usize::MAX),
            first_created_at_unix_seconds: first_entry.created_at_unix_seconds,
            last_created_at_unix_seconds: last.created_at_unix_seconds,
            last_turn_id: last.turn_id.clone(),
            agent_id: last.agent_id.clone(),
            pane_id: last.pane_id.clone(),
            project_root: saved_session_project_root(directory.as_deref()),
            directory,
            initial_prompt,
            latest_user_prompt,
        }))
    }

    /// Reads a bounded complete transcript prefix for summary reconstruction.
    fn inspect_initial(
        &self,
        conversation_id: &str,
        max_bytes: u64,
    ) -> Result<Vec<TranscriptEntry>> {
        let path = self.existing_transcript_path_for(conversation_id)?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut bytes = Vec::new();
        self.history_reader(conversation_id)?
            .take(max_bytes)
            .read_to_end(&mut bytes)?;
        bytes
            .split_inclusive(|byte| *byte == b'\n')
            .filter(|line| line.ends_with(b"\n") && !line.iter().all(u8::is_ascii_whitespace))
            .map(|line| {
                let line = raw_summary_text(line)?;
                decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))
            })
            .collect()
    }

    /// Writes the presentation sequence high-water mark.
    fn write_presentation_index(&self, conversation_id: &str, sequence: u64) -> Result<()> {
        let session_dir = self.ensure_session_dir(conversation_id)?;
        let path = session_dir.join(SESSION_PRESENTATION_INDEX_FILE_NAME);
        // Never open or remove legacy scratch. An ordinary stale file is inert;
        // a link or non-file at the reserved name requires operator attention.
        match std_fs::symlink_metadata(path.with_extension("tsv.pending")) {
            Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => {}
            Ok(_) => {
                return Err(TranscriptStoreError::conflict(
                    "presentation index staging is not a private regular file",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut stage = super::active_metadata::Stage::create(&session_dir)?;
        stage
            .file
            .set_permissions(std_fs::Permissions::from_mode(0o600))?;
        writeln!(stage.file, "{PRESENTATION_INDEX_VERSION}\t{sequence}")?;
        stage.file.sync_all()?;
        Self::check_selected_presentation_tail(&stage.path, &stage.file)?;
        std_fs::rename(&stage.path, &path)?;
        self.sync_presentation_session_dir(conversation_id)
    }

    /// Returns the numeric value and whether it is a qualified high-water mark.
    fn read_presentation_index(&self, conversation_id: &str) -> Result<Option<(u64, bool)>> {
        self.read_presentation_index_with_limit(conversation_id, None)
    }

    fn read_bounded_presentation_index(
        &self,
        conversation_id: &str,
    ) -> Result<Option<(u64, bool)>> {
        self.read_presentation_index_with_limit(conversation_id, Some(128))
    }

    fn read_presentation_index_with_limit(
        &self,
        conversation_id: &str,
        limit: Option<u64>,
    ) -> Result<Option<(u64, bool)>> {
        validate_conversation_id(conversation_id)?;
        let path = self
            .session_dir_for(conversation_id)?
            .join(SESSION_PRESENTATION_INDEX_FILE_NAME);
        let mut file =
            match Self::open_checked_presentation_tail(&path, OpenOptions::new().read(true)) {
                Ok(file) => file,
                Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
        let mut data = String::new();
        if let Some(limit) = limit {
            file.take(limit + 1).read_to_string(&mut data)?;
            if data.len() as u64 > limit {
                return Err(TranscriptStoreError::invalid_args(
                    "recorded presentation index exceeds the observation bound",
                ));
            }
        } else {
            file.read_to_string(&mut data)?;
        }
        let value = data.trim();
        if value.is_empty() {
            return Ok(None);
        }
        let (sequence, qualified) = match value.split_once('\t') {
            Some((PRESENTATION_INDEX_VERSION, sequence)) => (sequence, true),
            _ => (value, false),
        };
        sequence
            .parse::<u64>()
            .map(|sequence| Some((sequence, qualified)))
            .map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "presentation index is invalid: {error}"
                ))
            })
    }

    /// Streams presentation rows to recover only the first and latest entries.
    fn presentation_migration_summary(
        &self,
        conversation_id: &str,
        named: Option<&NamedAgentSession>,
    ) -> Result<Option<ConversationSummary>> {
        let mut first = None;
        let mut last = None;
        let sealed = PresentationHead::visit(
            &self.session_dir_for(conversation_id)?,
            conversation_id,
            self.read_presentation_compaction_witness(conversation_id)?
                .as_ref(),
            |row| {
                if first.is_none() {
                    first = Some(row.clone());
                }
                last = Some(row);
            },
        )?;
        let compressed_path = self.presentation_compressed_path_for(conversation_id)?;
        if !sealed && compressed_path.is_file() {
            let witness = self.read_presentation_compaction_witness(conversation_id)?;
            let compressed_len = std_fs::metadata(&compressed_path)?.len();
            let committed_len =
                self.committed_presentation_history_len(compressed_len, witness.as_ref())?;
            let committed_len = u64::try_from(committed_len).map_err(|_| {
                TranscriptStoreError::invalid_state("presentation history length overflow")
            })?;
            // Stream only the committed byte range so catalog reconstruction keeps
            // constant row memory even for large presentation-only histories.
            let decoder = zstd::stream::read::Decoder::new(BufReader::new(
                std_fs::File::open(&compressed_path)?.take(committed_len),
            ))
            .map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "presentation compressed history decode failed: {error}"
                ))
            })?;
            Self::read_presentation_bounds(BufReader::new(decoder), &mut first, &mut last)?;
        }
        let cleartext_path = self.presentation_path_for(conversation_id)?;
        if !sealed && cleartext_path.is_file() {
            Self::read_presentation_bounds(
                BufReader::new(std_fs::File::open(cleartext_path)?),
                &mut first,
                &mut last,
            )?;
        }
        let (Some(first), Some(last)) = (first, last) else {
            return Ok(None);
        };
        Ok(Some(ConversationSummary {
            conversation_id: conversation_id.to_string(),
            entries: 0,
            first_created_at_unix_seconds: first.created_at_unix_seconds,
            last_created_at_unix_seconds: last.created_at_unix_seconds,
            last_turn_id: last.turn_id.unwrap_or_default(),
            agent_id: String::new(),
            pane_id: last.pane_id,
            directory: named.and_then(|session| session.directory.clone()),
            project_root: saved_session_project_root(
                named.and_then(|session| session.directory.as_deref()),
            ),
            initial_prompt: None,
            latest_user_prompt: None,
        }))
    }

    /// Updates bounded first/latest presentation state from one line reader.
    fn read_presentation_bounds(
        mut reader: impl BufRead,
        first: &mut Option<AgentPresentationEntry>,
        last: &mut Option<AgentPresentationEntry>,
    ) -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.trim().is_empty() {
                continue;
            }
            let entry = AgentPresentationEntry::decode(line)?;
            if first.is_none() {
                *first = Some(entry.clone());
            }
            *last = Some(entry);
        }
    }

    /// Enforces active saved-session age and count retention in bounded batches.
    ///
    /// Age expiry is inclusive at the cutoff and completes before count
    /// enforcement. Protected durable conversations and archived rows are never
    /// deleted. Independent deletion failures are reported while later
    /// candidates continue.
    ///
    /// Unresumable version-one child rows are reclaimed first: reads report them
    /// as absent instead of deleting them, and a reclaimed row must not consume
    /// the count-retention budget.
    pub fn enforce_saved_session_retention(
        &self,
        now_unix_seconds: u64,
        protected_conversation_ids: &BTreeSet<String>,
    ) -> Result<SavedSessionRetentionReport> {
        const RETENTION_BATCH_LIMIT: usize = 256;
        const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

        let protected: BTreeSet<_> = protected_conversation_ids
            .iter()
            .map(|id| id.to_ascii_lowercase())
            .collect();
        let _ = catalog::quarantine_unrestorable_legacy_subagents_at_retention(self, &protected)?;
        let retention_seconds = self
            .saved_session_retention
            .retention_days
            .saturating_mul(SECONDS_PER_DAY);
        let cutoff_unix_seconds = now_unix_seconds.saturating_sub(retention_seconds);
        let mut excluded = protected.clone();
        let mut report = SavedSessionRetentionReport::default();

        loop {
            let candidates = catalog::age_retention_candidates(
                self,
                cutoff_unix_seconds,
                &excluded,
                RETENTION_BATCH_LIMIT,
            )?;
            if candidates.is_empty() {
                break;
            }
            self.delete_retention_candidates(candidates, &protected, &mut excluded, &mut report)?;
        }

        loop {
            let active_count = catalog::active_payload_session_count(self)?;
            let excess =
                active_count.saturating_sub(self.saved_session_retention.max_active_sessions);
            if excess == 0 {
                break;
            }
            let candidates = catalog::count_retention_candidates(
                self,
                &excluded,
                excess.min(RETENTION_BATCH_LIMIT),
            )?;
            if candidates.is_empty() {
                break;
            }
            self.delete_retention_candidates(candidates, &protected, &mut excluded, &mut report)?;
        }
        Ok(report)
    }

    /// Rechecks and deletes one bounded retention candidate batch.
    fn delete_retention_candidates(
        &self,
        candidates: Vec<String>,
        protected_conversation_ids: &BTreeSet<String>,
        excluded: &mut BTreeSet<String>,
        report: &mut SavedSessionRetentionReport,
    ) -> Result<()> {
        for conversation_id in candidates {
            excluded.insert(conversation_id.clone());
            // Lock acquisition itself can recover earlier mutations.
            if protected_conversation_ids.contains(&conversation_id.to_ascii_lowercase()) {
                continue;
            }
            let deletion = (|| {
                let _conversation_lock = self.acquire_conversation_lock(&conversation_id)?;
                if self.startup_refusal_is_retained(&conversation_id)?
                    || self.has_unsettled_append_receipts_locked(
                        &conversation_id,
                        &_conversation_lock,
                    )?
                {
                    return Ok(false);
                }
                let Some(record) = catalog::record_for_mutation(self, &conversation_id)? else {
                    return Ok(false);
                };
                if record.session.archived_at_unix_seconds.is_some()
                    || (!record.has_transcript && !record.has_presentation)
                {
                    return Ok(false);
                }
                let path = self.presentation_path_for(&conversation_id)?;
                let Some(_deletion_claim) = presentation_retention::claim_deletion(path)? else {
                    return Ok(false);
                };
                self.delete_locked(&conversation_id)
            })();
            match deletion {
                Ok(true) => report.deleted_conversation_ids.push(conversation_id),
                Ok(false) => {}
                Err(error) => report.failures.push(SavedSessionRetentionFailure {
                    conversation_id,
                    error: error.message().to_string(),
                }),
            }
        }
        Ok(())
    }

    /// Runs the ensure store dir operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn ensure_store_dir(&self) -> Result<()> {
        std_fs::create_dir_all(&self.root)?;
        set_private_dir_permissions(&self.root)?;
        Ok(())
    }

    /// Runs the ensure session dir operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn ensure_session_dir(&self, conversation_id: &str) -> Result<PathBuf> {
        self.ensure_store_dir()?;
        let session_dir = self.session_dir_for(conversation_id)?;
        std_fs::create_dir_all(&session_dir)?;
        set_private_dir_permissions(&session_dir)?;
        Ok(session_dir)
    }

    /// Runs the conversation exists operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn conversation_exists(&self, conversation_id: &str) -> Result<bool> {
        Ok(self.transcript_path_for(conversation_id)?.exists()
            || self.legacy_transcript_path_for(conversation_id)?.exists()
            || self.session_dir_for(conversation_id)?.exists())
    }

    /// Runs the existing transcript path for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn existing_transcript_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        raw_frontier::verify_directory(&self.session_dir_for(conversation_id)?, conversation_id)?;
        self.selected_raw_path(conversation_id)
    }

    /// Path identity only. History consumers must use the verified selector;
    /// the append lane checks the original descriptor and selected spans itself.
    pub(crate) fn selected_raw_path(&self, conversation_id: &str) -> Result<PathBuf> {
        let path = self.transcript_path_for(conversation_id)?;
        if path.try_exists()? {
            return Ok(path);
        }
        let legacy_path = self.legacy_transcript_path_for(conversation_id)?;
        if legacy_path != path && legacy_path.try_exists()? {
            return Ok(legacy_path);
        }
        Ok(path)
    }

    /// Runs the session dir for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn session_dir_for(&self, conversation_id: &str) -> Result<PathBuf> {
        validate_conversation_id(conversation_id)?;
        Ok(self.root.join(conversation_id))
    }

    /// Runs the transcript path for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn transcript_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        Ok(self
            .session_dir_for(conversation_id)?
            .join(SESSION_TRANSCRIPT_FILE_NAME))
    }

    /// Returns the durable conversation metadata sidecar path.
    fn conversation_metadata_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        Ok(self
            .session_dir_for(conversation_id)?
            .join(SESSION_METADATA_FILE_NAME))
    }

    /// Runs the presentation path for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    /// Reads one versioned conversation metadata record without taking a lock.
    fn read_conversation_metadata(&self, conversation_id: &str) -> Result<ConversationMetadata> {
        let path = self.conversation_metadata_path_for(conversation_id)?;
        if !path.exists() {
            return Ok(ConversationMetadata {
                version: SESSION_METADATA_VERSION,
                conversation_kind: "root".to_string(),
                budget_membership: None,
                primary_display_name: None,
                user_objective: None,
                parent_objective: None,
                parent_conversation_id: None,
                subagent_lifetime: mez_agent::SubagentLifetime::Task,
                subagent_scope: None,
                allowed_actions: None,
                subagent_lineage: None,
                agent_model_profile: None,
                agent_model_profile_selection: None,
                compaction_epoch_required: false,
                row_origins_required: false,
            });
        }
        let data = std_fs::read(&path)?;
        let metadata = serde_json::from_slice::<ConversationMetadata>(&data).map_err(|error| {
            TranscriptStoreError::invalid_args(format!(
                "conversation metadata decode failed: {error}"
            ))
        })?;
        match metadata.version {
            1 | 2 | 3 | 4 | 5 | SESSION_METADATA_VERSION => {}
            _ => {
                return Err(TranscriptStoreError::invalid_args(
                    "unsupported conversation metadata version",
                ));
            }
        }
        if let Some(objective) = metadata.user_objective.as_deref() {
            mez_agent::messaging::normalize_objective(objective)?;
        }
        if let Some(objective) = metadata.parent_objective.as_deref() {
            mez_agent::messaging::normalize_objective(objective)?;
        }
        validate_conversation_metadata_contract(&metadata)?;
        if metadata
            .budget_membership
            .as_ref()
            .is_some_and(|member| member.conversation != conversation_id)
        {
            return Err(TranscriptStoreError::conflict(
                "conversation budget membership subject mismatch",
            ));
        }
        Ok(metadata)
    }

    /// Reports whether a legacy child sidecar lacks the durable contract needed
    /// to resume it without granting authority it cannot prove.
    pub(super) fn is_unrestorable_legacy_subagent(&self, conversation_id: &str) -> Result<bool> {
        let metadata = self.read_conversation_metadata(conversation_id)?;
        Ok(metadata.version == 1
            && metadata.conversation_kind == "subagent"
            && (metadata.subagent_lineage.is_none() || metadata.allowed_actions.is_none()))
    }

    /// Reports whether durable metadata requires its compaction sidecar.
    /// Initial append settlement calls this under the conversation mutation
    /// lease so a sidecar-before-marker failure cannot retire its recovery owner.
    pub(super) fn compaction_epoch_marker_is_committed(
        &self,
        conversation_id: &str,
    ) -> Result<bool> {
        Ok(self
            .read_conversation_metadata_locked(conversation_id)?
            .compaction_epoch_required)
    }

    /// Creates the private payload directory for row-origin state only under
    /// existing mutation ownership. No source transcript content is rewritten.
    pub(super) fn row_origins_directory_locked(&self, conversation_id: &str) -> Result<PathBuf> {
        // Recovery and non-ordinary callers can reach the SQLite opener without
        // passing through ordinary receipt admission. Check before mode repair.
        super::row_origins::check_ordinary_placement_destination(
            &self.session_dir_for(conversation_id)?,
        )?;
        self.ensure_session_dir(conversation_id)
    }

    /// Refuses loss of identity state rather than deriving replacement origins.
    pub(super) fn row_origins_required_locked(&self, conversation_id: &str) -> Result<bool> {
        Ok(self
            .read_conversation_metadata_locked(conversation_id)?
            .row_origins_required)
    }

    /// Marks a synced origin database required before its IDs are exposed.
    pub(super) fn require_row_origins_locked(&self, conversation_id: &str) -> Result<()> {
        self.require_row_origins_with_promotion_locked(
            conversation_id,
            LegacyRawPromotion::Discover,
        )
    }

    /// Publishes the placement marker without deriving promotion authority
    /// from a fresh raw-file lookup after reconciliation.
    pub(super) fn require_row_origins_for_reconciled_raw_locked(
        &self,
        conversation_id: &str,
        source: &ReconciledRawTranscript,
    ) -> Result<()> {
        self.require_row_origins_for_raw_locked(conversation_id, &source.path, &source.file)
    }

    fn require_row_origins_for_raw_locked(
        &self,
        conversation_id: &str,
        path: &Path,
        file: &std_fs::File,
    ) -> Result<()> {
        self.check_selected_raw_transcript(conversation_id, path, file)?;
        let promotion = if path != self.transcript_path_for(conversation_id)? {
            LegacyRawPromotion::Checked(file)
        } else {
            LegacyRawPromotion::Preserve
        };
        self.require_row_origins_with_promotion_locked(conversation_id, promotion)
    }

    fn require_row_origins_with_promotion_locked(
        &self,
        conversation_id: &str,
        promotion: LegacyRawPromotion<'_>,
    ) -> Result<()> {
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        if !metadata.row_origins_required {
            metadata.row_origins_required = true;
            self.write_conversation_metadata_with_promotion_locked(
                conversation_id,
                &metadata,
                promotion,
            )?;
        }
        Ok(())
    }

    /// Requires the epoch sidecar without granting a publication acknowledgment.
    /// Normal writers mark durable authority; an exact typed initial receipt
    /// also guards its target before partial rows exist. Only that retained
    /// owner can repair its absent first manifest. Never reacquires flock.
    pub(super) fn require_compaction_epoch_locked(&self, conversation_id: &str) -> Result<()> {
        let mut metadata = self.read_conversation_metadata_locked(conversation_id)?;
        if !metadata.compaction_epoch_required {
            metadata.compaction_epoch_required = true;
            self.write_conversation_metadata_locked(conversation_id, &metadata)?;
        }
        Ok(())
    }

    /// Reads metadata while the caller owns the conversation mutation lock.
    fn read_conversation_metadata_locked(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationMetadata> {
        self.read_conversation_metadata(conversation_id)
    }

    /// Promotes the exact legacy archive selected for replay publication using
    /// the existing metadata transaction and its lifecycle recovery journal.
    /// The borrowed conversation lease stays with the publisher; this helper
    /// never reacquires flock or acknowledges ordinary appends. Existing custody
    /// must settle before the metadata owner can move the physical destination.
    /// Complete payload/metadata promotion is synced before head publication;
    /// later publication failure leaves a complete directory-format raw source.
    pub fn migrate_replay_archive_layout_locked(
        &self,
        conversation_id: &str,
        _lease: &std_fs::File,
    ) -> Result<()> {
        let transcript = self.transcript_path_for(conversation_id)?;
        if self.existing_transcript_path_for(conversation_id)? == transcript {
            return Ok(());
        }
        let metadata = self.read_conversation_metadata_locked(conversation_id)?;
        self.write_conversation_metadata_locked(conversation_id, &metadata)?;
        std_fs::File::open(&transcript)?.sync_all()?;
        std_fs::File::open(self.session_dir_for(conversation_id)?)?.sync_all()?;
        std_fs::File::open(&self.root)?.sync_all()?;
        self.upsert_catalog_from_files(conversation_id, None)?;
        self.remove_archive_recovery_journal(conversation_id)?;
        Ok(())
    }

    /// Atomically replaces metadata while the caller owns the conversation lock.
    fn write_conversation_metadata_locked(
        &self,
        conversation_id: &str,
        metadata: &ConversationMetadata,
    ) -> Result<()> {
        self.write_conversation_metadata_with_promotion_locked(
            conversation_id,
            metadata,
            LegacyRawPromotion::Discover,
        )
    }

    /// Publishes metadata under the lease with the caller's promotion authority.
    fn write_conversation_metadata_with_promotion_locked(
        &self,
        conversation_id: &str,
        metadata: &ConversationMetadata,
        authority: LegacyRawPromotion<'_>,
    ) -> Result<()> {
        self.retire_stale_active_delete_journal(conversation_id)?;
        let (promotion, checked) = match authority {
            LegacyRawPromotion::Discover => (
                self.promote_legacy_transcript_locked(conversation_id, None)?,
                None,
            ),
            LegacyRawPromotion::Preserve => (None, None),
            LegacyRawPromotion::Checked(file) => (
                self.promote_legacy_transcript_locked(conversation_id, Some(file))?,
                Some(file),
            ),
        };
        let session_dir = self.session_dir_for(conversation_id)?;
        let path = session_dir.join(SESSION_METADATA_FILE_NAME);
        let temp_path = session_dir.join(".metadata.json.tmp");
        let mut metadata = metadata.clone();
        metadata.version = SESSION_METADATA_VERSION;
        let write_result = (|| {
            self.ensure_session_dir(conversation_id)?;
            if let Some(promotion) = promotion.as_ref() {
                #[cfg(test)]
                {
                    let barrier = self.legacy_promotion_barrier.lock().unwrap().take();
                    if let Some(barrier) = barrier {
                        barrier.observed.send(()).unwrap();
                        barrier
                            .resume
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap();
                    }
                }
                #[cfg(any(test, feature = "test-support"))]
                if self
                    .fail_legacy_promotion_permissions_after_rename
                    .swap(false, Ordering::SeqCst)
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "injected legacy promotion permission failure after rename",
                    ));
                }
                if let Some(file) = checked {
                    Self::check_raw_transcript_at(&promotion.transcript_path, file)?;
                    file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
                } else {
                    set_private_file_permissions(&promotion.transcript_path)?;
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_metadata_write_after_promotion
                .swap(false, Ordering::SeqCst)
            {
                return Err(TranscriptStoreError::invalid_state(
                    "injected metadata write failure after legacy promotion",
                ));
            }
            let encoded = serde_json::to_vec(&metadata).map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "conversation metadata encode failed: {error}"
                ))
            })?;
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp_path)?;
            file.write_all(&encoded)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            set_private_file_permissions(&temp_path)?;
            std_fs::rename(&temp_path, &path)?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = std_fs::remove_file(&temp_path);
            if let Some(promotion) = promotion {
                self.rollback_legacy_transcript_promotion_locked(&promotion, checked)?;
                self.upsert_catalog_from_files(conversation_id, None)?;
                self.remove_archive_recovery_journal(conversation_id)?;
            }
            return Err(error);
        }
        Ok(())
    }

    /// Restores the exact metadata sidecar state from before a compound write.
    fn restore_conversation_metadata_snapshot_locked(
        &self,
        conversation_id: &str,
        metadata_path: &Path,
        previous_metadata: Option<&[u8]>,
    ) -> Result<()> {
        match previous_metadata {
            Some(previous_metadata) => {
                let temporary_path = self
                    .session_dir_for(conversation_id)?
                    .join(".metadata.json.rollback");
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&temporary_path)?;
                file.write_all(previous_metadata)?;
                file.sync_all()?;
                set_private_file_permissions(&temporary_path)?;
                std_fs::rename(temporary_path, metadata_path)?;
                set_private_file_permissions(metadata_path)?;
            }
            None if metadata_path.exists() => std_fs::remove_file(metadata_path)?,
            None => {}
        }
        Ok(())
    }

    /// Promotes a legacy root TSV into the directory payload before metadata is written.
    ///
    /// Metadata sidecars require a session directory. Moving the legacy payload
    /// into that directory as one locked transition ensures archive, restore,
    /// and deletion observe one complete payload rather than split transcript
    /// and metadata state.
    fn promote_legacy_transcript_locked(
        &self,
        conversation_id: &str,
        checked: Option<&std_fs::File>,
    ) -> Result<Option<LegacyTranscriptPromotion>> {
        let legacy_path = self.legacy_transcript_path_for(conversation_id)?;
        if checked.is_none() && !legacy_path.is_file() {
            return Ok(None);
        }
        let session_dir = self.ensure_session_dir(conversation_id)?;
        let transcript_path = session_dir.join(SESSION_TRANSCRIPT_FILE_NAME);
        if transcript_path.exists() {
            return Err(TranscriptStoreError::conflict(
                "legacy and directory transcript payloads both exist during metadata promotion",
            ));
        }
        self.write_archive_recovery_journal(
            conversation_id,
            ArchiveRecoveryOperation::PromoteLegacy,
            CatalogPayloadLayout::Directory,
        )?;
        if let Some(file) = checked {
            Self::check_raw_transcript_at(&legacy_path, file)?;
            Self::rename_qualified_raw_without_replacing(&legacy_path, &transcript_path)?;
        } else {
            std_fs::rename(&legacy_path, &transcript_path)?;
        }
        Ok(Some(LegacyTranscriptPromotion {
            legacy_path,
            transcript_path,
        }))
    }

    /// Restores a promoted legacy transcript after its metadata transaction fails.
    fn rollback_legacy_transcript_promotion_locked(
        &self,
        promotion: &LegacyTranscriptPromotion,
        checked: Option<&std_fs::File>,
    ) -> Result<()> {
        if let Some(file) = checked {
            // Leave the journal and receipt intact on an observed replacement.
            Self::check_raw_transcript_at(&promotion.transcript_path, file)?;
            Self::rename_qualified_raw_without_replacing(
                &promotion.transcript_path,
                &promotion.legacy_path,
            )?;
            Self::check_raw_transcript_at(&promotion.legacy_path, file)?;
            file.set_permissions(std_fs::Permissions::from_mode(0o600))?;
        } else if promotion.transcript_path.is_file() && !promotion.legacy_path.exists() {
            std_fs::rename(&promotion.transcript_path, &promotion.legacy_path)?;
            set_private_file_permissions(&promotion.legacy_path)?;
        }
        let Some(session_dir) = promotion.transcript_path.parent() else {
            return Err(TranscriptStoreError::invalid_state(
                "promoted transcript path has no session directory",
            ));
        };
        if session_dir.is_dir() && std_fs::read_dir(session_dir)?.next().is_none() {
            std_fs::remove_dir(session_dir)?;
        }
        Ok(())
    }

    /// Protects the destination from clobbering. The preceding source check
    /// is not an atomic compare-and-rename or a parent namespace lease.
    fn rename_qualified_raw_without_replacing(from: &Path, to: &Path) -> Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};

        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::EXIST) => Err(TranscriptStoreError::conflict(
                "transcript raw destination appeared during promotion",
            )),
            Err(error) => Err(std::io::Error::from(error).into()),
        }
    }

    fn presentation_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        Ok(self
            .session_dir_for(conversation_id)?
            .join(SESSION_PRESENTATION_FILE_NAME))
    }

    /// Runs the compressed presentation path operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn presentation_compressed_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        Ok(self
            .session_dir_for(conversation_id)?
            .join(SESSION_PRESENTATION_COMPRESSED_FILE_NAME))
    }

    /// Runs the agent session metadata path operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn agent_session_metadata_path(&self) -> PathBuf {
        self.root.join(ACTIVE_AGENT_SESSION_METADATA_FILE_NAME)
    }

    /// Acquires the exclusive advisory lock for named-session index mutation.
    fn acquire_named_sessions_lock(&self) -> Result<std_fs::File> {
        self.ensure_store_dir()?;
        let path = self.root.join(NAMED_AGENT_SESSIONS_LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        set_private_file_permissions(&path)?;
        flock(&file, FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
        Ok(file)
    }

    /// Reads and validates the complete named-session index.
    fn read_named_sessions_index(&self) -> Result<BTreeMap<String, NamedAgentSession>> {
        let path = self.root.join(NAMED_AGENT_SESSIONS_FILE_NAME);
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let mut data = String::new();
        std_fs::File::open(path)?.read_to_string(&mut data)?;
        let value: serde_json::Value = serde_json::from_str(&data).map_err(|error| {
            TranscriptStoreError::invalid_args(format!(
                "named-session index decode failed: {error}"
            ))
        })?;
        if value.get("version").and_then(serde_json::Value::as_u64)
            != Some(NAMED_AGENT_SESSIONS_VERSION)
        {
            return Err(TranscriptStoreError::invalid_args(
                "named-session index version is unsupported",
            ));
        }
        let sessions: Vec<NamedAgentSession> =
            serde_json::from_value(value.get("sessions").cloned().ok_or_else(|| {
                TranscriptStoreError::invalid_args("named-session index sessions are missing")
            })?)
            .map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "named-session index records are invalid: {error}"
                ))
            })?;
        let mut indexed = BTreeMap::new();
        for mut session in sessions {
            validate_conversation_id(&session.conversation_id)?;
            session.name = validate_agent_session_name(&session.name)?;
            if indexed
                .insert(session.conversation_id.clone(), session)
                .is_some()
            {
                return Err(TranscriptStoreError::invalid_args(
                    "named-session index contains duplicate conversations",
                ));
            }
        }
        Ok(indexed)
    }

    /// Atomically replaces the durable named-session index.
    fn write_named_sessions_index(
        &self,
        sessions: &BTreeMap<String, NamedAgentSession>,
    ) -> Result<()> {
        self.ensure_store_dir()?;
        let path = self.root.join(NAMED_AGENT_SESSIONS_FILE_NAME);
        let temp_path = self.root.join(".named-sessions.json.tmp");
        let encoded = serde_json::to_vec(&serde_json::json!({
            "version": NAMED_AGENT_SESSIONS_VERSION,
            "sessions": sessions.values().collect::<Vec<_>>(),
        }))
        .map_err(|error| {
            TranscriptStoreError::invalid_args(format!(
                "named-session index encode failed: {error}"
            ))
        })?;
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        set_private_file_permissions(&temp_path)?;
        std_fs::rename(&temp_path, &path)?;
        set_private_file_permissions(&path)?;
        Ok(())
    }

    /// Removes one durable name record while preserving all other names.
    pub(super) fn remove_named_session(&self, conversation_id: &str) -> Result<bool> {
        let _lock = self.acquire_named_sessions_lock()?;
        let mut sessions = self.read_named_sessions_index()?;
        let removed = sessions.remove(conversation_id).is_some();
        if removed {
            self.write_named_sessions_index(&sessions)?;
        }
        Ok(removed)
    }

    /// Persists one bounded mirror of the published objective for a conversation.
    ///
    /// Returns true only when the stored mirror changed. The value is bounded by
    /// the shared title rules before it is written, and the mirror is written
    /// only from the published objective value: the published discovery
    /// objective stays the source of truth. The mirror exists so archived and
    /// offline conversations can still resolve a policy-derived title.
    ///
    /// An objective that bounds to nothing retires any retained mirror so
    /// resolution falls through to the first prompt, an unchanged refresh is
    /// answered from this handle's last persisted value without reading the
    /// bounded index, and an unreadable index is treated as empty and rebuilt
    /// from this value.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mirror_session_objective(
        &self,
        conversation_id: &str,
        objective: &str,
        updated_at_unix_seconds: u64,
    ) -> Result<bool> {
        self.update_session_objective_mirror(
            conversation_id,
            objective,
            updated_at_unix_seconds,
            false,
            || true,
        )?
        .ok_or_else(|| {
            TranscriptStoreError::invalid_state(
                "blocking objective mirror admission was unavailable",
            )
        })
    }

    /// Attempts optional display-cache work without waiting for another writer.
    /// All filesystem operations still belong on a blocking worker. The exact
    /// caller revision is checked after lock admission and immediately before
    /// writing; a newer revision admitted during sync needs a serialized followup.
    /// None means contention, not persisted success. Errors preserve normal
    /// filesystem/normalization semantics for the caller to report content-free.
    pub fn try_mirror_session_objective_if_current(
        &self,
        conversation_id: &str,
        objective: &str,
        updated_at_unix_seconds: u64,
        is_current: impl Fn() -> bool,
    ) -> Result<Option<bool>> {
        self.update_session_objective_mirror(
            conversation_id,
            objective,
            updated_at_unix_seconds,
            true,
            is_current,
        )
    }

    /// Shares the unchanged value, clear, recovery and atomic-write owner across
    /// ordinary blocking callers and the optional nonblocking runtime worker.
    fn update_session_objective_mirror(
        &self,
        conversation_id: &str,
        objective: &str,
        updated_at_unix_seconds: u64,
        nonblocking: bool,
        is_current: impl Fn() -> bool,
    ) -> Result<Option<bool>> {
        validate_conversation_id(conversation_id)?;
        let objective = bound_session_title(objective);
        if let Some(objective) = &objective {
            if self.session_objective_mirror_is_unchanged(conversation_id, objective) {
                return Ok(Some(false));
            }
        } else {
            self.forget_session_objective_mirror(conversation_id);
            if !self.root.join(SESSION_OBJECTIVE_MIRRORS_FILE_NAME).exists() {
                return Ok(Some(false));
            }
        }
        let Some(_lock) = self.acquire_session_objective_mirrors_lock(nonblocking)? else {
            return Ok(None);
        };
        if !is_current() {
            return Ok(Some(false));
        }
        let write_read = self.read_session_objective_mirror_records_for_write()?;
        let mut mirrors = write_read.records;
        let changed = if let Some(objective) = &objective {
            mirrors.insert(
                conversation_id.to_string(),
                SessionObjectiveMirror {
                    conversation_id: conversation_id.to_string(),
                    objective: objective.clone(),
                    updated_at_unix_seconds,
                },
            );
            self.compact_session_objective_mirror_records(&mut mirrors, conversation_id);
            true
        } else {
            mirrors.remove(conversation_id).is_some()
        };
        if !is_current() {
            return Ok(Some(false));
        }
        if changed || write_read.recovered {
            self.write_session_objective_mirror_records(&mirrors)?;
        }
        if let Some(objective) = &objective {
            self.note_session_objective_mirror_written(conversation_id, objective);
        }
        Ok(Some(changed))
    }

    /// Removes one conversation's mirror while holding the index lock.
    ///
    /// Returns true when a retained mirror was pruned. An unreadable index is
    /// treated as empty and replaced with a valid empty index, so a delete can no
    /// longer be blocked by a corrupt cache file.
    pub(super) fn remove_session_objective_mirror(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        // Revoke immediately, even if lock/open fails. Repeat under the same
        // lock as writes to fence registrations installed while we waited.
        // Already-admitted writes finish before this prune, not after it.
        self.revoke_session_objective_mirror_work(conversation_id);
        let _lock = self
            .acquire_session_objective_mirrors_lock(false)?
            .ok_or_else(|| {
                TranscriptStoreError::invalid_state("blocking objective prune unavailable")
            })?;
        self.revoke_session_objective_mirror_work(conversation_id);
        self.forget_session_objective_mirror(conversation_id);
        if !self.root.join(SESSION_OBJECTIVE_MIRRORS_FILE_NAME).exists() {
            return Ok(false);
        }
        let write_read = self.read_session_objective_mirror_records_for_write()?;
        let mut mirrors = write_read.records;
        let removed = mirrors.remove(conversation_id).is_some();
        if removed || write_read.recovered {
            self.write_session_objective_mirror_records(&mirrors)?;
        }
        Ok(removed)
    }

    /// Loads one validated objective title mirror for focused tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn session_objective_mirror(
        &self,
        conversation_id: &str,
    ) -> Result<Option<SessionObjectiveMirror>> {
        validate_conversation_id(conversation_id)?;
        Ok(self
            .read_session_objective_mirror_records()?
            .remove(conversation_id))
    }

    /// Attaches persisted objective title mirrors to one bounded row set.
    ///
    /// The index is a cache, so an unreadable or invalid file degrades to no
    /// mirror and every row still renders from its summary and conversation id.
    fn attach_session_objective_titles(&self, sessions: &mut [SavedAgentSession]) {
        if sessions.is_empty() {
            return;
        }
        let mirrors = self
            .read_session_objective_mirror_records()
            .unwrap_or_default();
        let generated = self.read_session_title_mirror_records().unwrap_or_default();
        for session in sessions {
            session.objective_title = mirrors
                .get(&session.summary.conversation_id)
                .map(|record| record.objective.clone());
            session.generated_title = generated
                .get(&session.summary.conversation_id)
                .map(|record| record.title.clone());
        }
    }

    /// Persists one bounded generated display title for one conversation.
    ///
    /// Generated titles live in their own bounded sidecar so the objective
    /// mirror keeps its single-writer invariant of being written only from the
    /// published objective. The sidecar follows the same durability rules as
    /// that mirror: bounded entries, atomic temp+fsync+rename replacement under
    /// an advisory lock, validation on read, and quarantine-and-rebuild recovery
    /// on the next write. A title that bounds to nothing retires any retained
    /// value so the row falls back to the objective-derived title.
    pub fn mirror_session_generated_title(
        &self,
        conversation_id: &str,
        title: &str,
        updated_at_unix_seconds: u64,
    ) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        // A worker that started before its conversation was deleted must not
        // re-insert a row for a conversation that no longer exists.
        if self.session_title_mirror_was_deleted(conversation_id) {
            self.forget_session_title_mirror(conversation_id);
            return Ok(false);
        }
        let Some(title) = bound_session_title(title) else {
            return self.remove_session_title_mirror(conversation_id);
        };
        // Unchanged refreshes dominate on the serialized runtime thread, so they
        // are answered from the last value this handle persisted and never read
        // or write the bounded index.
        if self.session_title_mirror_is_unchanged(conversation_id, &title) {
            return Ok(false);
        }
        let _lock = self.acquire_session_title_mirrors_lock()?;
        let mut mirrors = self.read_session_title_mirror_records_for_write()?.records;
        mirrors.insert(
            conversation_id.to_string(),
            SessionTitleMirror {
                conversation_id: conversation_id.to_string(),
                title: title.clone(),
                updated_at_unix_seconds,
            },
        );
        self.compact_session_title_mirror_records(&mut mirrors, conversation_id);
        self.write_session_title_mirror_records(&mirrors)?;
        self.note_session_title_mirror_written(conversation_id, &title);
        Ok(true)
    }

    /// Removes one conversation's title mirror while holding the index lock.
    ///
    /// Returns true when a retained title was pruned. An unreadable index is
    /// treated as empty and replaced with a valid empty index, so a delete can
    /// never be blocked by a corrupt cache file.
    pub(super) fn remove_session_title_mirror(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        self.forget_session_title_mirror(conversation_id);
        if !self.root.join(SESSION_TITLE_MIRRORS_FILE_NAME).exists() {
            return Ok(false);
        }
        let _lock = self.acquire_session_title_mirrors_lock()?;
        let write_read = self.read_session_title_mirror_records_for_write()?;
        let mut mirrors = write_read.records;
        let removed = mirrors.remove(conversation_id).is_some();
        if removed || write_read.recovered {
            self.write_session_title_mirror_records(&mirrors)?;
        }
        Ok(removed)
    }

    /// Loads one validated generated-title mirror for one conversation.
    ///
    /// The read is bounded to one index load and is only used when title
    /// generation is being considered, never on the per-turn path.
    #[cfg(any(test, feature = "test-support"))]
    pub fn session_generated_title(
        &self,
        conversation_id: &str,
    ) -> Result<Option<SessionTitleMirror>> {
        validate_conversation_id(conversation_id)?;
        Ok(self
            .read_session_title_mirror_records()?
            .remove(conversation_id))
    }

    /// Reports whether one conversation still needs a generated title.
    ///
    /// A conversation with a durable manual name, or one that already has a
    /// stored generated title, must never spend a provider call on title
    /// generation. Both answers come from bounded indices that are never touched
    /// on the ordinary per-turn path, and a failed read is returned as an error
    /// instead of being folded into either answer: an unreadable index never
    /// implies a manual name. The unreadable generated-title index is quarantined
    /// so the next admission reads an empty index and the next write rebuilds it.
    pub fn session_title_generation_probe(
        &self,
        conversation_id: &str,
    ) -> Result<SessionTitleGenerationProbe> {
        validate_conversation_id(conversation_id)?;
        if self
            .read_named_sessions_index()?
            .contains_key(conversation_id)
        {
            return Ok(SessionTitleGenerationProbe {
                has_manual_name: true,
                has_stored_generated_title: false,
            });
        }
        match self.read_session_title_mirror_records() {
            Ok(records) => Ok(SessionTitleGenerationProbe {
                has_manual_name: false,
                has_stored_generated_title: records.contains_key(conversation_id),
            }),
            Err(error) => {
                self.quarantine_session_title_mirror_index();
                self.note_session_title_mirror_recovery(error.message());
                Err(error)
            }
        }
    }

    /// Acquires the exclusive advisory lock for title mirror index mutation.
    fn acquire_session_title_mirrors_lock(&self) -> Result<std_fs::File> {
        self.ensure_store_dir()?;
        let path = self.root.join(SESSION_TITLE_MIRRORS_LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        set_private_file_permissions(&path)?;
        flock(&file, FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
        Ok(file)
    }

    /// Reads and validates the complete generated-title mirror index.
    fn read_session_title_mirror_records(&self) -> Result<BTreeMap<String, SessionTitleMirror>> {
        self.note_session_title_mirror_index_read();
        let path = self.root.join(SESSION_TITLE_MIRRORS_FILE_NAME);
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        if std_fs::metadata(&path)?.len() > SESSION_TITLE_MIRRORS_MAX_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "generated session title index exceeds the bounded size",
            ));
        }
        let mut data = String::new();
        std_fs::File::open(path)?.read_to_string(&mut data)?;
        let value: serde_json::Value = serde_json::from_str(&data).map_err(|error| {
            TranscriptStoreError::invalid_args(format!(
                "generated session title decode failed: {error}"
            ))
        })?;
        if value.get("version").and_then(serde_json::Value::as_u64)
            != Some(SESSION_TITLE_MIRRORS_VERSION)
        {
            return Err(TranscriptStoreError::invalid_args(
                "generated session title index version is unsupported",
            ));
        }
        let records: Vec<SessionTitleMirror> =
            serde_json::from_value(value.get("titles").cloned().ok_or_else(|| {
                TranscriptStoreError::invalid_args("generated session title records are missing")
            })?)
            .map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "generated session title records are invalid: {error}"
                ))
            })?;
        let mut indexed: BTreeMap<String, SessionTitleMirror> = BTreeMap::new();
        for mut record in records {
            validate_conversation_id(&record.conversation_id)?;
            record.title = bound_session_title(&record.title).ok_or_else(|| {
                TranscriptStoreError::invalid_args("generated session title is invalid")
            })?;
            if indexed
                .insert(record.conversation_id.clone(), record)
                .is_some()
            {
                return Err(TranscriptStoreError::invalid_args(
                    "generated session title index contains duplicate conversations",
                ));
            }
        }
        Ok(indexed)
    }

    /// Atomically replaces the durable generated-title mirror index.
    fn write_session_title_mirror_records(
        &self,
        mirrors: &BTreeMap<String, SessionTitleMirror>,
    ) -> Result<()> {
        self.ensure_store_dir()?;
        self.note_session_title_mirror_index_write();
        let path = self.root.join(SESSION_TITLE_MIRRORS_FILE_NAME);
        let temp_path = self.root.join(SESSION_TITLE_MIRRORS_TEMP_FILE_NAME);
        let encoded = encode_session_title_mirror_records(mirrors)?;
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        set_private_file_permissions(&temp_path)?;
        std_fs::rename(&temp_path, &path)?;
        set_private_file_permissions(&path)?;
        Ok(())
    }

    /// Reads the title index for a write, treating an unreadable index as empty.
    ///
    /// The index is a display cache, never the source of truth, so a corrupt,
    /// version-mismatched, or over-budget file must not permanently disable
    /// title mirroring. The unreadable file is moved aside under one bounded
    /// quarantine name, one bounded diagnostic is recorded, and the caller
    /// rebuilds the index from the value it is writing.
    fn read_session_title_mirror_records_for_write(&self) -> Result<SessionTitleMirrorWriteRead> {
        match self.read_session_title_mirror_records() {
            Ok(records) => Ok(SessionTitleMirrorWriteRead {
                records,
                recovered: false,
            }),
            Err(error) => {
                self.quarantine_session_title_mirror_index();
                self.note_session_title_mirror_recovery(error.message());
                Ok(SessionTitleMirrorWriteRead {
                    records: BTreeMap::new(),
                    recovered: true,
                })
            }
        }
    }

    /// Moves one unreadable title index aside under a bounded quarantine name.
    ///
    /// Quarantine is best effort: a failed move never fails the write, because
    /// the atomic rebuild replaces the index anyway, and only one bounded
    /// quarantine copy is ever retained.
    fn quarantine_session_title_mirror_index(&self) {
        let path = self.root.join(SESSION_TITLE_MIRRORS_FILE_NAME);
        let quarantine = self.root.join(SESSION_TITLE_MIRRORS_QUARANTINE_FILE_NAME);
        let _ = std_fs::remove_file(&quarantine);
        let _ = std_fs::rename(&path, &quarantine);
    }

    /// Drops the oldest titles so the persisted index stays within its bounds.
    ///
    /// The incoming conversation is always retained, so a title write can never
    /// be refused: oldest-`updated_at` titles are dropped until the index holds
    /// at most the configured maximum. The byte bound stays a read-side guard,
    /// where an over-budget index is quarantined and rebuilt from the incoming
    /// value instead of permanently disabling title mirroring.
    fn compact_session_title_mirror_records(
        &self,
        mirrors: &mut BTreeMap<String, SessionTitleMirror>,
        keep_conversation_id: &str,
    ) {
        let excess = mirrors
            .len()
            .saturating_sub(self.session_title_mirror_max_entries);
        if excess == 0 {
            return;
        }
        let mut evictable = mirrors
            .iter()
            .filter(|(conversation_id, _)| conversation_id.as_str() != keep_conversation_id)
            .map(|(conversation_id, record)| {
                (record.updated_at_unix_seconds, conversation_id.clone())
            })
            .collect::<Vec<_>>();
        evictable.sort();
        for (_, conversation_id) in evictable.into_iter().take(excess) {
            mirrors.remove(&conversation_id);
        }
    }

    /// Records one bounded generated-title mirror recovery diagnostic.
    fn note_session_title_mirror_recovery(&self, reason: &str) {
        let bounded = reason
            .chars()
            .filter(|character| !is_display_format_character(*character))
            .take(SESSION_TITLE_MIRROR_RECOVERY_REASON_MAX_CHARS)
            .collect::<String>();
        if let Ok(mut state) = self.session_title_mirror_handle_state().lock() {
            state.recoveries = state.recoveries.saturating_add(1);
            state.last_recovery_reason = Some(bounded);
        }
    }

    /// Returns the shared throttle and diagnostic state for this handle.
    fn session_title_mirror_handle_state(&self) -> &Mutex<SessionTitleMirrorHandleState> {
        &self.session_title_mirrors
    }

    /// Returns bounded diagnostics for this handle's generated-title mirrors.
    ///
    /// The report follows the objective mirror pattern: counts plus one bounded
    /// reason, and never mirror content or conversation identifiers.
    pub fn session_title_mirror_status(&self) -> SessionTitleMirrorStatus {
        let quarantined_index = self
            .root
            .join(SESSION_TITLE_MIRRORS_QUARANTINE_FILE_NAME)
            .is_file();
        self.session_title_mirror_handle_state()
            .lock()
            .map(|state| SessionTitleMirrorStatus {
                index_reads: state.index_reads,
                index_writes: state.index_writes,
                recoveries: state.recoveries,
                last_recovery_reason: state.last_recovery_reason.clone(),
                quarantined_index,
            })
            .unwrap_or(SessionTitleMirrorStatus {
                quarantined_index,
                ..SessionTitleMirrorStatus::default()
            })
    }

    /// Counts one generated-title mirror index read attempt.
    fn note_session_title_mirror_index_read(&self) {
        if let Ok(mut state) = self.session_title_mirror_handle_state().lock() {
            state.index_reads = state.index_reads.saturating_add(1);
        }
    }

    /// Counts one generated-title mirror index write.
    fn note_session_title_mirror_index_write(&self) {
        if let Ok(mut state) = self.session_title_mirror_handle_state().lock() {
            state.index_writes = state.index_writes.saturating_add(1);
        }
    }

    /// Reports whether one conversation was deleted through this handle.
    fn session_title_mirror_was_deleted(&self, conversation_id: &str) -> bool {
        self.session_title_mirror_handle_state()
            .lock()
            .map(|state| {
                state
                    .deleted_conversations
                    .iter()
                    .any(|deleted| deleted == conversation_id)
            })
            .unwrap_or(false)
    }

    /// Remembers one deleted conversation until this handle is dropped.
    pub(super) fn note_session_title_mirror_deleted(&self, conversation_id: &str) {
        let Ok(mut state) = self.session_title_mirror_handle_state().lock() else {
            return;
        };
        if state
            .deleted_conversations
            .iter()
            .any(|deleted| deleted == conversation_id)
        {
            return;
        }
        state
            .deleted_conversations
            .push(conversation_id.to_string());
        let excess = state
            .deleted_conversations
            .len()
            .saturating_sub(SESSION_TITLE_MIRROR_DELETED_MAX_ENTRIES);
        if excess > 0 {
            state.deleted_conversations.drain(..excess);
        }
    }

    /// Reports whether this handle already persisted the same bounded title.
    ///
    /// The throttle is per handle, so a value written by another process can be
    /// skipped until the title changes. That is acceptable for a display cache
    /// and is what keeps an unchanged refresh off the index.
    fn session_title_mirror_is_unchanged(&self, conversation_id: &str, title: &str) -> bool {
        self.session_title_mirror_handle_state()
            .lock()
            .map(|state| {
                state.last_mirrored.as_ref()
                    == Some(&(conversation_id.to_string(), title.to_string()))
            })
            .unwrap_or(false)
    }

    /// Records the title this handle most recently persisted.
    fn note_session_title_mirror_written(&self, conversation_id: &str, title: &str) {
        if let Ok(mut state) = self.session_title_mirror_handle_state().lock() {
            state.last_mirrored = Some((conversation_id.to_string(), title.to_string()));
        }
    }

    /// Clears this handle's throttle entry for one pruned conversation.
    fn forget_session_title_mirror(&self, conversation_id: &str) {
        let Ok(mut state) = self.session_title_mirror_handle_state().lock() else {
            return;
        };
        if state
            .last_mirrored
            .as_ref()
            .is_some_and(|(id, _)| id == conversation_id)
        {
            state.last_mirrored = None;
        }
    }

    /// Acquires the exclusive advisory lock for objective mirror index mutation.
    fn acquire_session_objective_mirrors_lock(
        &self,
        nonblocking: bool,
    ) -> Result<Option<std_fs::File>> {
        self.ensure_store_dir()?;
        let path = self.root.join(SESSION_OBJECTIVE_MIRRORS_LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        set_private_file_permissions(&path)?;
        let mode = if nonblocking {
            FlockOperation::NonBlockingLockExclusive
        } else {
            FlockOperation::LockExclusive
        };
        match flock(&file, mode) {
            Ok(()) => Ok(Some(file)),
            Err(error) if nonblocking && error == rustix::io::Errno::WOULDBLOCK => Ok(None),
            Err(error) => Err(std::io::Error::from(error).into()),
        }
    }

    /// Reads and validates the complete objective title mirror index.
    fn read_session_objective_mirror_records(
        &self,
    ) -> Result<BTreeMap<String, SessionObjectiveMirror>> {
        self.note_session_objective_mirror_index_read();
        let path = self.root.join(SESSION_OBJECTIVE_MIRRORS_FILE_NAME);
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        if std_fs::metadata(&path)?.len() > SESSION_OBJECTIVE_MIRRORS_MAX_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "objective title mirror index exceeds the bounded size",
            ));
        }
        let mut data = String::new();
        std_fs::File::open(path)?.read_to_string(&mut data)?;
        let value: serde_json::Value = serde_json::from_str(&data).map_err(|error| {
            TranscriptStoreError::invalid_args(format!(
                "objective title mirror decode failed: {error}"
            ))
        })?;
        if value.get("version").and_then(serde_json::Value::as_u64)
            != Some(SESSION_OBJECTIVE_MIRRORS_VERSION)
        {
            return Err(TranscriptStoreError::invalid_args(
                "objective title mirror index version is unsupported",
            ));
        }
        let records: Vec<SessionObjectiveMirror> =
            serde_json::from_value(value.get("objectives").cloned().ok_or_else(|| {
                TranscriptStoreError::invalid_args("objective title mirror records are missing")
            })?)
            .map_err(|error| {
                TranscriptStoreError::invalid_args(format!(
                    "objective title mirror records are invalid: {error}"
                ))
            })?;
        let mut indexed = BTreeMap::new();
        for mut record in records {
            validate_conversation_id(&record.conversation_id)?;
            record.objective = bound_session_title(&record.objective).ok_or_else(|| {
                TranscriptStoreError::invalid_args("objective title mirror objective is invalid")
            })?;
            if indexed
                .insert(record.conversation_id.clone(), record)
                .is_some()
            {
                return Err(TranscriptStoreError::invalid_args(
                    "objective title mirror index contains duplicate conversations",
                ));
            }
        }
        Ok(indexed)
    }

    /// Atomically replaces the durable objective title mirror index.
    fn write_session_objective_mirror_records(
        &self,
        mirrors: &BTreeMap<String, SessionObjectiveMirror>,
    ) -> Result<()> {
        self.ensure_store_dir()?;
        let path = self.root.join(SESSION_OBJECTIVE_MIRRORS_FILE_NAME);
        let temp_path = self.root.join(SESSION_OBJECTIVE_MIRRORS_TEMP_FILE_NAME);
        let encoded = encode_session_objective_mirror_records(mirrors)?;
        self.note_session_objective_mirror_index_write();
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        set_private_file_permissions(&temp_path)?;
        std_fs::rename(&temp_path, &path)?;
        set_private_file_permissions(&path)?;
        Ok(())
    }

    /// Returns bounded diagnostics for this handle's objective title mirrors.
    ///
    /// The report follows the catalog status pattern: counts plus one bounded
    /// reason, and never mirror content or conversation identifiers.
    ///
    /// The counters are per store handle, while `quarantined_index` reports the
    /// durable quarantined file an operator can inspect on disk.
    pub fn session_objective_mirror_status(&self) -> SessionObjectiveMirrorStatus {
        let quarantined_index = self
            .root
            .join(SESSION_OBJECTIVE_MIRRORS_QUARANTINE_FILE_NAME)
            .is_file();
        self.session_objective_mirror_handle_state()
            .lock()
            .map(|state| SessionObjectiveMirrorStatus {
                index_reads: state.index_reads,
                index_writes: state.index_writes,
                recoveries: state.recoveries,
                last_recovery_reason: state.last_recovery_reason.clone(),
                quarantined_index,
            })
            .unwrap_or(SessionObjectiveMirrorStatus {
                quarantined_index,
                ..SessionObjectiveMirrorStatus::default()
            })
    }

    /// Returns the shared throttle and diagnostic state for this handle.
    fn session_objective_mirror_handle_state(&self) -> &Mutex<SessionObjectiveMirrorHandleState> {
        &self.session_objective_mirrors
    }

    /// Registers a pending optional owner using memory and try_lock only. A
    /// fresh registration is a new publication, even for a previously deleted
    /// CID; revoked tokens never reactivate. None means truthful admission
    /// refusal (capacity/contention/poison), not unchanged or persisted success.
    pub fn register_session_objective_mirror_work(
        &self,
        conversation_id: &str,
    ) -> Option<Arc<AtomicBool>> {
        let mut state = self
            .session_objective_mirror_handle_state()
            .try_lock()
            .ok()?;
        state.registrations.retain(|(_, registration)| {
            registration
                .upgrade()
                .is_some_and(|token| token.load(Ordering::Acquire))
        });
        if state.registrations.len() >= SESSION_OBJECTIVE_MIRROR_REGISTRATIONS_MAX {
            return None;
        }
        let token = Arc::new(AtomicBool::new(true));
        state
            .registrations
            .push((conversation_id.to_string(), Arc::downgrade(&token)));
        Some(token)
    }

    /// Revokes exact-CID registrations shared by store clones. The mutex never
    /// spans I/O. Poison recovery is intentional: deletion must still invalidate
    /// every retained token rather than silently authorize a stale cache write.
    fn revoke_session_objective_mirror_work(&self, conversation_id: &str) {
        let mut state = self
            .session_objective_mirror_handle_state()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.registrations.retain(|(id, registration)| {
            let Some(token) = registration.upgrade() else {
                return false;
            };
            if id == conversation_id {
                token.store(false, Ordering::Release);
                false
            } else {
                token.load(Ordering::Acquire)
            }
        });
    }

    /// Reports whether this handle already persisted the same bounded objective.
    ///
    /// The throttle is per handle, so a value written by another process can be
    /// skipped until the published objective changes. That is acceptable for a
    /// display cache and is what keeps an unchanged refresh off the index.
    fn session_objective_mirror_is_unchanged(
        &self,
        conversation_id: &str,
        objective: &str,
    ) -> bool {
        self.session_objective_mirror_handle_state()
            .lock()
            .map(|state| {
                state.last_mirrored.as_ref()
                    == Some(&(conversation_id.to_string(), objective.to_string()))
            })
            .unwrap_or(false)
    }

    /// Records the mirror value this handle most recently persisted.
    fn note_session_objective_mirror_written(&self, conversation_id: &str, objective: &str) {
        if let Ok(mut state) = self.session_objective_mirror_handle_state().lock() {
            state.last_mirrored = Some((conversation_id.to_string(), objective.to_string()));
        }
    }

    /// Clears this handle's throttle entry for one pruned conversation.
    fn forget_session_objective_mirror(&self, conversation_id: &str) {
        let Ok(mut state) = self.session_objective_mirror_handle_state().lock() else {
            return;
        };
        if state
            .last_mirrored
            .as_ref()
            .is_some_and(|(id, _)| id == conversation_id)
        {
            state.last_mirrored = None;
        }
    }

    /// Counts one objective title mirror index read attempt.
    fn note_session_objective_mirror_index_read(&self) {
        if let Ok(mut state) = self.session_objective_mirror_handle_state().lock() {
            state.index_reads = state.index_reads.saturating_add(1);
        }
    }

    /// Counts one objective title mirror index write.
    fn note_session_objective_mirror_index_write(&self) {
        if let Ok(mut state) = self.session_objective_mirror_handle_state().lock() {
            state.index_writes = state.index_writes.saturating_add(1);
        }
    }

    /// Records one bounded objective title mirror recovery diagnostic.
    fn note_session_objective_mirror_recovery(&self, reason: &str) {
        let bounded = reason
            .chars()
            .filter(|character| !is_display_format_character(*character))
            .take(SESSION_OBJECTIVE_MIRROR_RECOVERY_REASON_MAX_CHARS)
            .collect::<String>();
        if let Ok(mut state) = self.session_objective_mirror_handle_state().lock() {
            state.recoveries = state.recoveries.saturating_add(1);
            state.last_recovery_reason = Some(bounded);
        }
    }

    /// Reads the mirror index for a write, treating an unreadable index as empty.
    ///
    /// The index is a display cache, never the source of truth, so a corrupt,
    /// version-mismatched, or over-budget file must not permanently disable
    /// mirroring. The unreadable file is moved aside under one bounded quarantine
    /// name, one bounded diagnostic is recorded, and the caller rebuilds the
    /// index from the value it is writing. Row rendering still degrades to no
    /// mirror for an unreadable index.
    fn read_session_objective_mirror_records_for_write(
        &self,
    ) -> Result<SessionObjectiveMirrorWriteRead> {
        match self.read_session_objective_mirror_records() {
            Ok(records) => Ok(SessionObjectiveMirrorWriteRead {
                records,
                recovered: false,
            }),
            Err(error) => {
                self.quarantine_session_objective_mirror_index();
                self.note_session_objective_mirror_recovery(error.message());
                Ok(SessionObjectiveMirrorWriteRead {
                    records: BTreeMap::new(),
                    recovered: true,
                })
            }
        }
    }

    /// Moves one unreadable mirror index aside under a bounded quarantine name.
    ///
    /// Quarantine is best effort: a failed move never fails the write, because
    /// the atomic rebuild replaces the index anyway, and only one bounded
    /// quarantine copy is ever retained.
    fn quarantine_session_objective_mirror_index(&self) {
        let path = self.root.join(SESSION_OBJECTIVE_MIRRORS_FILE_NAME);
        let quarantine = self
            .root
            .join(SESSION_OBJECTIVE_MIRRORS_QUARANTINE_FILE_NAME);
        let _ = std_fs::remove_file(&quarantine);
        let _ = std_fs::rename(&path, &quarantine);
    }

    /// Drops the oldest mirrors so the persisted index stays within its bounds.
    ///
    /// The incoming conversation is always retained, so a mirror write can never
    /// be refused: oldest-`updated_at` mirrors are dropped until the index holds
    /// at most `SESSION_OBJECTIVE_MIRRORS_MAX_ENTRIES` entries. The 4 MiB byte
    /// bound stays a guard on the read side, where an over-budget index is
    /// quarantined and rebuilt from the incoming value instead of permanently
    /// disabling mirroring.
    fn compact_session_objective_mirror_records(
        &self,
        mirrors: &mut BTreeMap<String, SessionObjectiveMirror>,
        keep_conversation_id: &str,
    ) {
        let excess = mirrors
            .len()
            .saturating_sub(SESSION_OBJECTIVE_MIRRORS_MAX_ENTRIES);
        if excess == 0 {
            return;
        }
        let mut evictable = mirrors
            .iter()
            .filter(|(conversation_id, _)| conversation_id.as_str() != keep_conversation_id)
            .map(|(conversation_id, record)| {
                (record.updated_at_unix_seconds, conversation_id.clone())
            })
            .collect::<Vec<_>>();
        evictable.sort();
        for (_, conversation_id) in evictable.into_iter().take(excess) {
            mirrors.remove(&conversation_id);
        }
    }

    /// Returns the durable naming timestamp retained for archive rebuild metadata.
    pub(super) fn archive_named_at_unix_seconds(
        &self,
        conversation_id: &str,
    ) -> Result<Option<u64>> {
        validate_conversation_id(conversation_id)?;
        let _lock = self.acquire_named_sessions_lock()?;
        Ok(self
            .read_named_sessions_index()?
            .remove(conversation_id)
            .map(|session| session.named_at_unix_seconds))
    }

    /// Reports whether one conversation's user-assigned name is picker-preferred.
    ///
    /// Retained archive sidecars mirror only the name and its timestamp, so the
    /// bounded naming index stays the authority for the preferred-name
    /// partition. A conversation with no index record keeps the durable
    /// preferred default that records written before the flag existed decode to.
    pub(super) fn archive_name_preferred(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        Ok(self
            .read_named_sessions_index()?
            .get(conversation_id)
            .map(|session| !session.ephemeral)
            .unwrap_or(true))
    }

    /// Runs the legacy transcript path for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn legacy_transcript_path_for(&self, conversation_id: &str) -> Result<PathBuf> {
        validate_conversation_id(conversation_id)?;
        if is_root_control_conversation_id(conversation_id) {
            return self.transcript_path_for(conversation_id);
        }
        Ok(self.root.join(format!("{conversation_id}.tsv")))
    }
}

/// Decode only the selected raw archive bytes, not metadata or path errors.
fn raw_summary_text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|error| {
        TranscriptStoreError::invalid_args(format!("transcript is not UTF-8: {error}"))
            .mark_raw_row_decode()
    })
}

/// Omit a decoder failure only for a current Initial binding or a retained
/// refusal from an earlier Initial launch. Neither is usable history.
fn accept_catalog_import_candidate(
    store: &AgentTranscriptStore,
    result: Result<Option<CatalogCandidate>>,
    conversation: &str,
    eligible: Option<&BTreeSet<&str>>,
    refusals: &mut BTreeMap<String, TranscriptStoreError>,
    deferred: &mut BTreeSet<String>,
) -> Result<Option<CatalogCandidate>> {
    match result {
        Err(error)
            if (error.is_raw_row_decode() || error.is_summary_decode()) && eligible.is_some() =>
        {
            let current_binding = eligible.is_some_and(|ids| ids.contains(conversation));
            let retained = store.startup_refusal_is_retained(conversation)?;
            if !current_binding && !retained {
                return Err(error);
            }
            if error.is_summary_decode() {
                // Do not take a conversation lease while holding the catalog
                // lock. Startup will check the real archive and exact receipt.
                deferred.insert(conversation.to_owned());
                return Ok(None);
            }
            refusals.insert(
                conversation.to_owned(),
                TranscriptStoreError::invalid_state(
                    "required transcript archive has malformed rows during catalog import",
                ),
            );
            Ok(None)
        }
        result => result,
    }
}

/// Encodes one complete objective title mirror index.
fn encode_session_objective_mirror_records(
    mirrors: &BTreeMap<String, SessionObjectiveMirror>,
) -> Result<Vec<u8>> {
    serde_json::to_vec(&serde_json::json!({
        "version": SESSION_OBJECTIVE_MIRRORS_VERSION,
        "objectives": mirrors.values().collect::<Vec<_>>(),
    }))
    .map_err(|error| {
        TranscriptStoreError::invalid_args(format!("objective title mirror encode failed: {error}"))
    })
}

/// Encodes one complete generated-title mirror index.
fn encode_session_title_mirror_records(
    mirrors: &BTreeMap<String, SessionTitleMirror>,
) -> Result<Vec<u8>> {
    serde_json::to_vec(&serde_json::json!({
        "version": SESSION_TITLE_MIRRORS_VERSION,
        "titles": mirrors.values().collect::<Vec<_>>(),
    }))
    .map_err(|error| {
        TranscriptStoreError::invalid_args(format!(
            "generated session title encode failed: {error}"
        ))
    })
}

/// Returns whether one root entry belongs to a shared non-transcript TSV store.
fn is_root_control_tsv_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| ROOT_CONTROL_TSV_FILE_NAMES.contains(&name))
}

/// Returns whether an identifier is reserved by a root-owned control TSV.
fn is_root_control_conversation_id(conversation_id: &str) -> bool {
    ROOT_CONTROL_TSV_FILE_NAMES.iter().any(|file_name| {
        file_name
            .strip_suffix(".tsv")
            .is_some_and(|stem| stem == conversation_id)
    })
}

/// Encodes one conversation summary sidecar as compact JSON.
fn encode_conversation_summary(summary: &ConversationSummary) -> String {
    serde_json::json!({
        "version": 1,
        "conversation_id": summary.conversation_id,
        "entries": summary.entries,
        "first_created_at_unix_seconds": summary.first_created_at_unix_seconds,
        "last_created_at_unix_seconds": summary.last_created_at_unix_seconds,
        "last_turn_id": summary.last_turn_id,
        "agent_id": summary.agent_id,
        "pane_id": summary.pane_id,
        "directory": summary.directory,
        "project_root": summary.project_root,
        "initial_prompt": summary.initial_prompt,
        "latest_user_prompt": summary.latest_user_prompt,
    })
    .to_string()
}

/// Normalizes and validates one user-assigned agent-session name.
fn validate_agent_session_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(TranscriptStoreError::invalid_args(
            "agent session name must not be empty",
        ));
    }
    if name.chars().any(is_display_format_character) {
        return Err(TranscriptStoreError::invalid_args(
            "agent session name must not contain control or format characters",
        ));
    }
    if name.chars().count() > MAX_AGENT_SESSION_NAME_CHARS {
        return Err(TranscriptStoreError::invalid_args(format!(
            "agent session name must not exceed {MAX_AGENT_SESSION_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_string())
}

/// Decodes one conversation summary sidecar and validates required fields.
fn decode_conversation_summary(line: &str) -> Result<ConversationSummary> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|error| {
        TranscriptStoreError::invalid_args(format!("conversation summary decode failed: {error}"))
    })?;
    if value.get("version").and_then(|field| field.as_u64()) != Some(1) {
        return Err(TranscriptStoreError::invalid_args(
            "conversation summary version is invalid",
        ));
    }
    let conversation_id = required_summary_string(&value, "conversation_id")?;
    validate_conversation_id(&conversation_id)?;
    let summary = ConversationSummary {
        conversation_id,
        entries: required_summary_u64(&value, "entries")?
            .try_into()
            .unwrap_or(usize::MAX),
        first_created_at_unix_seconds: required_summary_u64(
            &value,
            "first_created_at_unix_seconds",
        )?,
        last_created_at_unix_seconds: required_summary_u64(&value, "last_created_at_unix_seconds")?,
        last_turn_id: required_summary_string(&value, "last_turn_id")?,
        agent_id: required_summary_string(&value, "agent_id")?,
        pane_id: required_summary_string(&value, "pane_id")?,
        directory: optional_summary_string(&value, "directory"),
        project_root: optional_summary_string(&value, "project_root"),
        initial_prompt: optional_summary_string(&value, "initial_prompt"),
        latest_user_prompt: optional_summary_string(&value, "latest_user_prompt"),
    };
    Ok(summary)
}

/// Reads one required string from a summary JSON object.
fn required_summary_string(value: &serde_json::Value, field: &str) -> Result<String> {
    value
        .get(field)
        .and_then(|field| field.as_str())
        .filter(|field| !field.trim().is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            TranscriptStoreError::invalid_args(format!("conversation summary {field} is invalid"))
        })
}

/// Reads one required u64 from a summary JSON object.
fn required_summary_u64(value: &serde_json::Value, field: &str) -> Result<u64> {
    value
        .get(field)
        .and_then(|field| field.as_u64())
        .ok_or_else(|| {
            TranscriptStoreError::invalid_args(format!("conversation summary {field} is invalid"))
        })
}

/// Reads one optional string from a summary JSON object.
fn optional_summary_string(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(|field| field.as_str())
        .filter(|field| !field.trim().is_empty())
        .map(ToOwned::to_owned)
}

/// Returns the best directory hint in one transcript entry.
fn transcript_entry_directory(entry: &TranscriptEntry) -> Option<String> {
    (entry.role == mez_agent::transcript::TranscriptRole::System)
        .then(|| {
            entry.content.lines().find_map(|line| {
                line.strip_prefix("cwd=")
                    .or_else(|| line.strip_prefix("working_directory="))
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
            })
        })
        .flatten()
}

/// Resolves a retained working directory to a canonical project key when it exists.
/// Missing historical directories stay unscoped instead of inventing an identity.
pub fn saved_session_project_root(directory: Option<&str>) -> Option<String> {
    // The catalog column is display/index metadata, so it uses the transcript
    // owner's derivation instead of the product's trust-bearing discovery.
    crate::saved_session_project_root(directory)
}
