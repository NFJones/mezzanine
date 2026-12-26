//! Runtime persistence repositories and deferred external-effect ownership.
//!
//! This component owns concrete repository handles, durable pane references,
//! adapter handoff modes, sequence reservations, and queues that cross from
//! serialized runtime transitions into external I/O workers. It does not own
//! configuration, authorization policy, or control connection state.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use crate::security::audit::AuditLog;
use crate::storage::registry::SessionRegistry;
use crate::storage::snapshot::SnapshotRepository;
use crate::storage::token_usage::TokenUsageStore;
use crate::storage::transcript::AgentTranscriptStore;
use mez_core::ids::ClientId;
use mez_terminal::TerminalSize;

use super::RuntimeSideEffect;

mod adapters;
mod audit;
pub(crate) use audit::RuntimeAuditWriterIdentity;
mod bookkeeping;
mod config_writes;
pub use config_writes::ConfigWriteReceipt;
mod pending_history;
#[cfg(test)]
mod test_support;
mod transcript_admission;
#[cfg(test)]
pub(crate) use bookkeeping::RuntimeCompletionCandidateAcceptance;
pub(crate) use bookkeeping::{RuntimeBookkeepingClaimIdentity, RuntimeCompletionCandidateWitness};
pub(crate) use pending_history::RuntimePendingTranscriptContext;
pub(crate) use transcript_admission::{
    RuntimeTranscriptAdmissionStamp, RuntimeTranscriptNextSequence,
};
mod effects;
/// Whole-payload ownership of initial fork publication, including empty tails.
mod initial_transcripts;
mod objective_mirrors;
pub use objective_mirrors::RuntimeObjectiveMirrorStatus;
pub(crate) use objective_mirrors::RuntimeObjectiveMirrorWork;
mod static_presentation;
pub(crate) use static_presentation::{
    PresentationIndexRecoveryClaim, PresentationIndexRecoveryCompletion,
};
/// Exact settled-occurrence persistence ownership, separate from screen state.
mod steering;
mod stores;

/// One worker-owned transcript append with its original live store retained.
#[derive(Debug)]
struct InFlightTranscriptBatch {
    store: AgentTranscriptStore,
    path: std::path::PathBuf,
    batch: crate::storage::transcript::TranscriptAppendBatch,
}

impl InFlightTranscriptBatch {
    /// Store provenance is supplied only after physical claim authentication.
    /// Compatibility observations without a claim still use value matching.
    fn matches(
        &self,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        store: Option<&AgentTranscriptStore>,
    ) -> bool {
        self.path == path
            && match store {
                Some(store) => {
                    self.store.shares_handle_identity(store)
                        && self.batch.shares_ordinary_proposal(batch)
                }
                None => self.batch == *batch,
            }
    }
}

/// Actor-issued ownership of one append, before worker-side coalescing.
#[derive(Debug)]
struct InFlightPresentationWrite {
    conversation_id: String,
    path: std::path::PathBuf,
    screen_owner: Option<u64>,
    entries: usize,
}

/// Owns repository handles and deferred effects for one application runtime.
#[derive(Debug, Default)]
pub(crate) struct RuntimePersistenceComponent {
    /// Optional cache work owns one physical worker plus bounded newest values.
    objective_mirrors: objective_mirrors::ObjectiveMirrorQueue,
    snapshot_repository: Option<SnapshotRepository>,
    agent_transcript_store: Option<AgentTranscriptStore>,
    /// Revokes ordinary prompt work that captured the absence of a store.
    prompt_without_store_epoch: crate::runtime::service_state::RuntimePromptWorkerEpoch,
    token_usage_store: Option<TokenUsageStore>,
    /// Qualified mapping cache; missing means unavailable, not an empty inventory.
    accounting_projects: Option<Vec<crate::storage::token_usage::AccountingProjectRecord>>,
    /// Runtime-local clock override for deterministic accounting fixtures.
    #[cfg(test)]
    token_usage_time_for_tests: Option<u64>,
    token_usage_health_error: RefCell<Option<String>>,
    /// Missing write evidence remains a gap until explicit recovery is proven.
    token_usage_write_gap: std::cell::Cell<bool>,
    session_registry: Option<SessionRegistry>,
    audit_log: Option<AuditLog>,
    /// Allocation identity changes on attachment/removal, not ordinary appends.
    audit_writer_identity: std::sync::Arc<()>,
    /// A failed staged append may already own effects; native use fails closed.
    audit_writer_unproven: bool,
    queued_pane_input_effects: Vec<RuntimeSideEffect>,
    /// Next transient family to visit after a capacity-bounded source transfer.
    pub(super) deferred_transient_family_cursor: usize,
    queued_pane_resize_effects: BTreeMap<String, RuntimeSideEffect>,
    expected_pane_resize_sizes: BTreeMap<String, TerminalSize>,
    queued_pane_termination_effects: BTreeMap<String, RuntimeSideEffect>,
    queued_pane_pipe_effects: Vec<(String, RuntimeSideEffect)>,
    queued_audit_effects: Vec<RuntimeSideEffect>,
    queued_transcript_effects: Vec<RuntimeSideEffect>,
    /// Unchecked chronology candidates; never exposed as accepted transcript rows.
    bookkeeping_candidates: Vec<crate::runtime::RuntimeBookkeepingCandidate>,
    /// Unproven reuse settlement denies history admission without issuing I/O.
    reuse_history_quarantine: BTreeMap<String, crate::MezError>,
    /// Receipt workers check this deny-only mirror at the storage entry boundary.
    reuse_receipt_fences: std::sync::Arc<std::sync::RwLock<BTreeSet<String>>>,
    /// Ordinary completion appends with optional budget attribution.
    completion_appends: Vec<bookkeeping::CompletionAppend>,
    /// Exact worker generations currently checking candidates.
    bookkeeping_claims: BTreeMap<u64, RuntimeBookkeepingClaimIdentity>,
    next_bookkeeping_generation: u64,
    /// Transcript writes handed to the external worker but not yet settled.
    in_flight_transcript_entries: BTreeMap<(String, u64), Vec<InFlightTranscriptBatch>>,
    /// Initial publication owns its complete batch independently of row count.
    in_flight_initial_transcripts: BTreeMap<
        String,
        Vec<(
            std::path::PathBuf,
            crate::storage::transcript::TranscriptAppendBatch,
        )>,
    >,
    metadata_checkpoint_generations: BTreeMap<String, u64>,
    pending_session_archive_conversation_ids: BTreeSet<String>,
    pending_session_archive_resumes: BTreeMap<String, (ClientId, String)>,
    saved_session_retention_pending: bool,
    saved_session_retention_rerun_requested: bool,
    saved_session_retention_rerun_schedule_next: bool,
    queued_token_usage_effects: Vec<RuntimeSideEffect>,
    queued_provider_settlement_effects: Vec<RuntimeSideEffect>,
    queued_config_effects: Vec<RuntimeSideEffect>,
    /// One exact newest primary write, bounded independently of command count.
    latest_primary_config_write: Option<ConfigWriteReceipt>,
    queued_program_hook_effects: Vec<RuntimeSideEffect>,
    deferred_transcript_next_sequences:
        BTreeMap<(std::path::PathBuf, String), transcript_admission::TranscriptAdmission>,
    /// Counts unsettled attempts (including queued ones), not physical rows.
    pending_presentation_writes: BTreeMap<String, usize>,
    in_flight_presentation_writes: BTreeMap<u64, InFlightPresentationWrite>,
    next_presentation_write_attempt: u64,
    static_presentation_writes: static_presentation::StaticPresentationWrites,
    /// Immutable steering writes retained until exact acknowledgement or retry exhaustion.
    steering_presentation_writes: BTreeMap<(String, String), RuntimeSideEffect>,
    /// Monotonic persistence attempt identity for stale-result rejection.
    next_steering_presentation_generation: u64,
    pane_transcript_refs: BTreeMap<String, Vec<String>>,
    audit_effects_use_adapter: bool,
    pane_pipe_effects_use_adapter: bool,
    transcript_effects_use_adapter: bool,
    token_usage_effects_use_adapter: bool,
    provider_settlement_effects_use_adapter: bool,
    registry_effects_use_adapter: bool,
    config_effects_use_adapter: bool,
    hook_effects_use_adapter: bool,
}
