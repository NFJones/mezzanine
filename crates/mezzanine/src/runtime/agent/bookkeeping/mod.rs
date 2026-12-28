//! Runtime agent transcript and usage bookkeeping helpers.
//!
//! This module owns durable transcript entry construction, retained patch
//! records, copyable assistant output, and provider token/quota accounting. It
//! keeps persistence and accounting details out of execution-state code.
//! A stopped turn's existing hint carries its own original estimate and stable
//! snapshot without changing semantic text, row count or source authority.

use super::{
    ActionResult, ActionStatus, AgentActionPayload, AgentTurnExecution, AgentTurnRecord, BTreeMap,
    ContextSourceKind, MezError, ModelProfile, ModelTokenUsage, ModelTokenUsageKey,
    ProviderQuotaUsage, Result, RuntimeAgentCopyOutput, RuntimeAgentPatchRecord,
    RuntimeSessionService, RuntimeSideEffect, TranscriptEntry, TranscriptRole,
    current_unix_seconds, discover_project_root, next_transcript_sequence,
    runtime_action_status_name, runtime_agent_provider_context_usage_display,
    runtime_unrecovered_action_failure_output, transcript_entries_for_execution,
};
use crate::storage::token_usage::new_token_usage_event_id;
use crate::storage::transcript::{ConversationTranscriptRead, canonical_transcript_entry_identity};
use mez_agent::TranscriptContextEvent;
use std::collections::BTreeSet;

mod checked_source;
mod physical_source;
pub(crate) use physical_source::RuntimeTranscriptPrefixReceipt;
mod completion_archive;
pub(crate) use checked_source::RuntimeCompletionCheckedSource;
mod message_prefix;
mod occurrences;
mod projection;
use crate::runtime::persistence::RuntimeBookkeepingClaimIdentity;
use completion_archive::RuntimeCompletionArchiveRead;
#[cfg(test)]
mod detached_native_tests;
#[cfg(test)]
mod native_input_tests;
#[cfg(test)]
mod peer_lifecycle_tests;
pub(in crate::runtime::agent) use projection::{
    RuntimeTranscriptProjection, RuntimeTranscriptProjectionMetadata,
};

fn peer_source_sequence(event: &TranscriptContextEvent) -> Option<u64> {
    match event {
        TranscriptContextEvent::NativePeerMessage { event } => Some(event.event_sequence),
        TranscriptContextEvent::PromptBoundary {
            source: ContextSourceKind::PeerMessage,
            event_sequence,
            ..
        } => *event_sequence,
        _ => None,
    }
}

/// Maximum recent execution groups retained for in-process idempotency.
const RUNTIME_PERSISTED_EXECUTION_TRANSCRIPT_LIMIT: usize = 4096;

/// Immutable chronology read captured before execution or interruption bookkeeping.
/// The checked store projection owns archive integrity; queued rows remain logical only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeBookkeepingTranscriptReadWork {
    store: crate::storage::transcript::AgentTranscriptStore,
    conversation_id: String,
    pane_id: String,
    turn_id: String,
    transcript_entries: u64,
    transcript_high_water: u64,
    compaction_epoch: u64,
    committed_prefix_required: bool,
    pending: Vec<TranscriptEntry>,
    /// Exact inherited occurrences may already belong to an earlier turn.
    occurrences: BTreeSet<mez_agent::ContextBlockOccurrenceId>,
    /// Descriptive attribution captured with this source, never append authority.
    budget_root: Option<(String, String)>,
    /// The saved terminal read matched a join with this root at issuance.
    joined_terminal: bool,
    /// The original terminal reuse iteration requires its exact append ACK.
    pub(crate) reuse_terminal: bool,
    /// Completion handoff reads keep their original store/frontier/epoch even
    /// after the live pane moves. They confer no authority on a later binding.
    frozen_completion: bool,
}

impl RuntimeBookkeepingTranscriptReadWork {
    /// Original writer-qualified attribution, independent of the current pane.
    pub(in crate::runtime::agent) fn budget_root(&self) -> Option<&(String, String)> {
        self.budget_root.as_ref()
    }

    /// Supplies descriptive fixture provenance without changing append authority.
    #[cfg(test)]
    pub(crate) fn set_budget_root_for_tests(&mut self, root: (String, String)) {
        self.budget_root = Some(root);
    }

    /// Freezes the original actor-captured owner for a completion handoff.
    /// Archive validation and sequence allocation still happen on the worker;
    /// this flag forbids substituting a new live conversation snapshot.
    pub(crate) fn freeze_completion(mut self) -> Self {
        self.frozen_completion = true;
        self
    }

    /// Rejects history after its captured pane changes conversations.
    pub(crate) fn check_owner(&self, service: &RuntimeSessionService) -> Result<()> {
        if service
            .agent_shell_store()
            .get(&self.pane_id)
            .is_none_or(|session| {
                session.session_id != self.conversation_id
                    || session.transcript_entries != self.transcript_entries
            })
            || service.agent_compaction_epoch(&self.pane_id) != self.compaction_epoch
        {
            return Err(MezError::invalid_state(
                "bookkeeping conversation or history changed before transcript acceptance",
            ));
        }
        Ok(())
    }

    /// Reads one coherent logical history without accessing live runtime state.
    pub(crate) fn execute(&self) -> Result<Vec<TranscriptEntry>> {
        Ok(self
            .store
            .conversation_transcript_view(
                &self.conversation_id,
                if self.frozen_completion {
                    ConversationTranscriptRead::All
                } else {
                    ConversationTranscriptRead::ForTurnAndOccurrences(
                        &self.turn_id,
                        &self.occurrences,
                    )
                },
                self.committed_prefix_required,
                &self.pending,
            )?
            .logical)
    }

    /// Reads the store sequence on the same worker that checks turn chronology.
    pub(crate) fn next_sequence(&self) -> Result<u64> {
        let committed = next_transcript_sequence(&self.store, &self.conversation_id)?;
        self.next_with_pending(committed)
    }

    /// Provider finalization checks both history and sequence under one lease.
    pub(crate) fn execute_provider_read(
        &self,
        cancelled: impl Fn() -> bool,
    ) -> Result<(Vec<TranscriptEntry>, u64)> {
        let (view, next) = self
            .store
            .conversation_transcript_view_and_next_cancellable(
                &self.conversation_id,
                if self.frozen_completion {
                    ConversationTranscriptRead::All
                } else {
                    ConversationTranscriptRead::ForTurnAndOccurrences(
                        &self.turn_id,
                        &self.occurrences,
                    )
                },
                self.committed_prefix_required,
                &self.pending,
                cancelled,
            )?;
        let logical_next = self.next_with_pending(next)?;
        if self.reuse_terminal {
            // Only a contiguous suffix of exact pending rows can account for
            // any part of the captured frontier not on disk yet.
            let pending: BTreeSet<_> = self.pending.iter().map(|row| row.sequence).collect();
            let mut committed_required = self.transcript_high_water;
            while committed_required > 0 && pending.contains(&committed_required) {
                committed_required -= 1;
            }
            if next <= committed_required || logical_next <= self.transcript_high_water {
                return Err(MezError::invalid_state(
                    "required reuse transcript prefix is missing or shortened; start a fresh conversation",
                ));
            }
        }
        Ok((view.logical, logical_next))
    }

    fn next_with_pending(&self, committed: u64) -> Result<u64> {
        self.pending.iter().try_fold(committed, |next, entry| {
            entry
                .sequence
                .checked_add(1)
                .map(|pending| next.max(pending))
                .ok_or_else(|| {
                    MezError::invalid_state("original transcript pending sequence is exhausted")
                })
        })
    }
}

/// Immutable chronology retained independently of terminal turn cleanup.
#[derive(Clone)]
pub(crate) struct RuntimeBookkeepingCandidate {
    pub(crate) generation: u64,
    /// Actual retained-candidate receipt; not part of immutable source bytes.
    pub(crate) checked_source: Option<RuntimeCompletionCheckedSource>,
    pub(crate) turn: AgentTurnRecord,
    /// Conversation evidence retained even if its pane is replaced or removed.
    pub(crate) read: RuntimeBookkeepingTranscriptReadWork,
    pub(crate) persistence_key: (String, String),
    pub(crate) entries: Vec<TranscriptEntry>,
    /// Once-allocated physical append proposal retained through checked retries.
    append_proposal: Option<crate::storage::transcript::TranscriptAppendBatch>,
    /// Original typed terminal source needs physical append settlement before
    /// another prompt/peer can acquire this conversation's history.
    terminal_append_required: bool,
    /// The exact ordinary MCP proposal uses a finite live-writer retry budget.
    pub(crate) ordinary_mcp_append: bool,
    /// Post-Stop diagnostic evidence cannot impose a session-wide admission fence.
    detached_native_diagnostic: bool,
    /// Checked admission retains this same candidate as a receipt fence, not
    /// another read job. Only its exact original append completion retires it.
    pub(crate) awaiting_terminal_append: bool,
    pub(crate) directory: Option<TranscriptEntry>,
    pub(crate) blocked: bool,
    /// Runtime failure metadata is not immutable evidence identity.
    pub(crate) failure: Option<Box<MezError>>,
    pub(crate) publication_failure: Option<Box<MezError>>,
}

impl std::fmt::Debug for RuntimeBookkeepingCandidate {
    /// Canonical rows/full typed errors stay owned, not generically printed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeBookkeepingCandidate")
            .field("generation", &self.generation)
            .field("turn_id", &self.turn.turn_id)
            .field("entries", &self.entries.len())
            .field("has_directory", &self.directory.is_some())
            .field("blocked", &self.blocked)
            .field(
                "failure_kind",
                &self.failure.as_ref().map(|error| error.kind()),
            )
            .field(
                "publication_failure_kind",
                &self.publication_failure.as_ref().map(|error| error.kind()),
            )
            .finish()
    }
}

impl RuntimeBookkeepingCandidate {
    /// Uses the existing exact-append fence for an original ordinary MCP
    /// result, without changing budgeted or detached settlement policy.
    pub(in crate::runtime::agent) fn require_ordinary_mcp_append(&mut self) {
        if self.read.budget_root().is_none() {
            self.terminal_append_required = true;
            self.ordinary_mcp_append = true;
        }
    }

    /// Exercises exact snapshot discrimination without supplying a new row.
    #[cfg(test)]
    pub(crate) fn require_terminal_append_for_tests(&mut self) {
        self.terminal_append_required = true;
    }

    /// Required bookkeeping retains its existing conversation fence. An
    /// optional detached diagnostic fences only the original physical target.
    pub(crate) fn fences_history_at(
        &self,
        conversation: &str,
        store: Option<&crate::storage::transcript::AgentTranscriptStore>,
    ) -> bool {
        (self.turn.conversation_id == conversation
            || (self.read.reuse_terminal
                && self.turn.conversation_id.eq_ignore_ascii_case(conversation)))
            && (!self.detached_native_diagnostic
                || store.is_some_and(|store| self.same_target(store)))
    }

    /// Preserve same-target order without letting diagnostic custody on an
    /// old store block an ordinary candidate on its replacement.
    pub(crate) fn shares_bookkeeping_order(&self, other: &Self) -> bool {
        self.turn.conversation_id == other.turn.conversation_id
            && (!(self.detached_native_diagnostic || other.detached_native_diagnostic)
                || self.same_target(&other.read.store))
    }

    fn same_target(&self, other: &crate::storage::transcript::AgentTranscriptStore) -> bool {
        let conversation = &self.turn.conversation_id;
        match (
            self.bookkeeping_target(),
            other.transcript_path(conversation),
        ) {
            (Some(original), Ok(other)) => original == other,
            _ => true, // An unqualified path cannot prove independence.
        }
    }

    pub(crate) fn bookkeeping_target(&self) -> Option<std::path::PathBuf> {
        self.read
            .store
            .transcript_path(&self.turn.conversation_id)
            .ok()
    }

    pub(crate) fn is_detached_archive_diagnostic(&self) -> bool {
        self.detached_native_diagnostic
    }

    /// A checked completion append is required settlement even without a
    /// typed terminal rewrite. Neither kind acquires a root after capture.
    pub(crate) fn required_terminal_archive_root(&self) -> Option<&(String, String)> {
        if (self.terminal_append_required
            || self.read.frozen_completion
            || self.read.joined_terminal)
            && !self.detached_native_diagnostic
        {
            self.read.budget_root.as_ref()
        } else {
            None
        }
    }

    /// Borrows the existing actual proposal while this checked candidate waits
    /// for settlement. Its store/path/full batch remain the receipt identity.
    pub(crate) fn terminal_append_proposal(
        &self,
    ) -> Option<(
        &crate::storage::transcript::AgentTranscriptStore,
        &crate::storage::transcript::TranscriptAppendBatch,
    )> {
        if !self.awaiting_terminal_append {
            return None;
        }
        Some((&self.read.store, self.append_proposal.as_ref()?))
    }

    /// Freezes descriptive append identity only after final physical placement
    /// is checked. Retry cannot reconstruct a new owner from equal raw rows.
    fn append_proposal_for(
        &mut self,
        entries: &[TranscriptEntry],
    ) -> Result<crate::storage::transcript::TranscriptAppendBatch> {
        if let Some(proposal) = &self.append_proposal {
            if proposal.entries() != entries {
                return Err(MezError::conflict(
                    "retained append proposal changed physical source",
                ));
            }
            return Ok(proposal.clone());
        }
        let proposal =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(entries.to_vec())?;
        self.append_proposal = Some(proposal.clone());
        Ok(proposal)
    }

    /// Canonically encodes exact immutable evidence and original checked-read
    /// ownership. Runtime generation/blocked state are not evidence identity.
    /// This is an in-process handoff identity, not a new transcript wire format.
    pub(crate) fn completion_snapshot_bytes(&self) -> Result<Vec<u8>> {
        use std::os::unix::ffi::OsStrExt;
        // These are the two existing producer namespaces, not arbitrary keys.
        let key_matches_original = self.persistence_key.0 == self.turn.conversation_id
            && (self.persistence_key.1 == self.turn.turn_id
                || self.persistence_key.1 == format!("interrupted:{}", self.turn.turn_id));
        if self.read.conversation_id != self.turn.conversation_id
            || self.read.pane_id != self.turn.pane_id
            || self.read.turn_id != self.turn.turn_id
            || !key_matches_original
        {
            return Err(MezError::invalid_state(
                "completion candidate differs from original transcript owner",
            ));
        }
        if self
            .entries
            .iter()
            .chain(self.directory.iter())
            .chain(self.read.pending.iter())
            .any(|entry| entry.conversation_id != self.turn.conversation_id)
        {
            return Err(MezError::invalid_state(
                "completion candidate contains foreign conversation evidence",
            ));
        }
        #[derive(serde::Serialize)]
        struct Entry<'a> {
            conversation: &'a str,
            sequence: u64,
            created_at: u64,
            role: &'static str,
            turn: &'a str,
            agent: &'a str,
            pane: &'a str,
            content: &'a str,
        }
        /// Captures all existing entry fields without adding a persistence format.
        fn entry(value: &TranscriptEntry) -> Result<Entry<'_>> {
            value
                .validate()
                .map_err(|error| MezError::invalid_state(error.to_string()))?;
            Ok(Entry {
                conversation: &value.conversation_id,
                sequence: value.sequence,
                created_at: value.created_at_unix_seconds,
                role: match value.role {
                    TranscriptRole::User => "user",
                    TranscriptRole::Assistant => "assistant",
                    TranscriptRole::Tool => "tool",
                    TranscriptRole::System => "system",
                },
                turn: &value.turn_id,
                agent: &value.agent_id,
                pane: &value.pane_id,
                content: &value.content,
            })
        }
        #[derive(serde::Serialize)]
        struct Snapshot<'a> {
            version: u8,
            path: &'a [u8],
            conversation: &'a str,
            pane: &'a str,
            turn: &'a str,
            agent: &'a str,
            frontier: u64,
            epoch: u64,
            committed_prefix_required: bool,
            frozen_completion: bool,
            terminal_append_required: bool,
            detached_native_diagnostic: bool,
            budget_root: &'a Option<(String, String)>,
            occurrences: &'a BTreeSet<mez_agent::ContextBlockOccurrenceId>,
            pending: Vec<Entry<'a>>,
            persistence_key: &'a (String, String),
            entries: Vec<Entry<'a>>,
            directory: Option<Entry<'a>>,
        }
        let path = self
            .read
            .store
            .transcript_path(&self.read.conversation_id)?;
        serde_json::to_vec(&Snapshot {
            version: 1,
            path: path.as_os_str().as_bytes(),
            conversation: &self.turn.conversation_id,
            pane: &self.turn.pane_id,
            turn: &self.turn.turn_id,
            agent: &self.turn.agent_id,
            frontier: self.read.transcript_entries,
            epoch: self.read.compaction_epoch,
            committed_prefix_required: self.read.committed_prefix_required,
            frozen_completion: self.read.frozen_completion,
            terminal_append_required: self.terminal_append_required,
            detached_native_diagnostic: self.detached_native_diagnostic,
            budget_root: &self.read.budget_root,
            occurrences: &self.read.occurrences,
            pending: self
                .read
                .pending
                .iter()
                .map(entry)
                .collect::<Result<Vec<_>>>()?,
            persistence_key: &self.persistence_key,
            entries: self.entries.iter().map(entry).collect::<Result<Vec<_>>>()?,
            directory: self.directory.as_ref().map(entry).transpose()?,
        })
        .map_err(|_| MezError::invalid_state("completion evidence snapshot encoding failed"))
    }
}

/// Exact candidate and actor-captured history checked by a blocking worker.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeBookkeepingCandidateWork {
    pub(crate) candidate: RuntimeBookkeepingCandidate,
    pub(crate) read: RuntimeBookkeepingTranscriptReadWork,
    completion_archive: Option<Box<RuntimeCompletionArchiveRead>>,
    completion_capture_error: Option<Box<MezError>>,
    claim: Option<RuntimeBookkeepingClaimIdentity>,
}

impl RuntimeBookkeepingCandidateWork {
    /// Returns checked turn history and store sequence without accessing actor state.
    pub(crate) fn execute(&self) -> Result<(Vec<TranscriptEntry>, u64)> {
        if let Some(error) = &self.completion_capture_error {
            return Err((**error).clone());
        }
        if self.read.frozen_completion {
            if let Some(source) = &self.candidate.checked_source {
                source.enter()?;
            }
            return self
                .completion_archive
                .as_ref()
                .ok_or_else(|| {
                    MezError::invalid_state("original archive read has no admission fence")
                })?
                .execute(&self.read);
        }
        if self.read.reuse_terminal {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            return self
                .read
                .execute_provider_read(|| std::time::Instant::now() >= deadline);
        }
        Ok((self.read.execute()?, self.read.next_sequence()?))
    }
}

impl RuntimeSessionService {
    pub(crate) fn joined_archive_requires_transcript_claim(
        &self,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.persistence
            .joined_archive_requires_transcript_claim(path, batch)
    }

    /// Bare or claim-only events cannot settle an ordinary checked archive.
    pub(crate) fn checked_archive_requires_transcript_attempt(
        &self,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.persistence
            .checked_archive_requires_transcript_attempt(path, batch)
    }

    /// Exposes a deny-only set for newly dispatched history work.
    pub(crate) fn reuse_quarantined_conversations(&self) -> impl Iterator<Item = &String> {
        self.persistence.reuse_quarantined_conversations()
    }

    /// Captures the original worker's deny-only receipt fence.
    pub(crate) fn reuse_receipt_fences(
        &self,
    ) -> std::sync::Arc<std::sync::RwLock<BTreeSet<String>>> {
        self.persistence.reuse_receipt_fences()
    }

    /// Identifies a reuse iteration's exact archive, including after Stop.
    pub(crate) fn is_reuse_archive_append(
        &self,
        store: &crate::storage::transcript::AgentTranscriptStore,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.persistence.is_reuse_archive_append(store, path, batch)
    }

    /// Keeps the original proposal fenced when its journal cannot be admitted.
    pub(crate) fn retain_reuse_archive_receipt_refusal(
        &mut self,
        store: &crate::storage::transcript::AgentTranscriptStore,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        if !self.persistence.is_reuse_archive_append(store, path, batch) {
            return false;
        }
        self.persistence.fail_terminal_bookkeeping_append(
            path,
            batch,
            Some(store),
            "original reuse archive receipt was refused; start a fresh conversation",
        );
        true
    }

    /// Identifies the original ordinary MCP append, not a matching turn or row.
    pub(crate) fn is_ordinary_mcp_archive_append(
        &self,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.persistence.is_ordinary_mcp_archive_append(path, batch)
    }

    /// Records the exact checked append's first permanent admission refusal.
    pub(crate) fn retain_ordinary_mcp_receipt_refusal(
        &mut self,
        store: &crate::storage::transcript::AgentTranscriptStore,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        error: &MezError,
    ) -> bool {
        self.persistence
            .retain_ordinary_mcp_receipt_refusal(store, path, batch, error)
    }

    #[cfg(test)]
    pub(crate) fn bookkeeping_failure_for_tests(&self, conversation: &str) -> Option<MezError> {
        self.persistence.bookkeeping_failure(conversation)
    }

    /// A reuse iteration may only recapture history after its exact append ACK.
    pub(super) fn reuse_loop_owns_bookkeeping(&self, turn: &AgentTurnRecord) -> bool {
        self.agent_loop_turn(&turn.turn_id).is_some_and(|owner| {
            self.agent_loop_state_by_id(&owner.loop_id).is_some_and(|state| {
                state.mode == crate::runtime::agent_state::RuntimeAgentLoopMode::ReuseCurrentConversation
                    && state.iteration == owner.iteration
                    && state.execution_pane_id == turn.pane_id
            })
        })
    }

    /// Capture while the exact join still owns the child. Later read refresh
    /// must not relabel it after the result has been handed to the parent.
    fn qualify_joined_terminal_read(
        &self,
        read: &mut RuntimeBookkeepingTranscriptReadWork,
        turn: &AgentTurnRecord,
        terminal: bool,
    ) {
        read.reuse_terminal = terminal && self.reuse_loop_owns_bookkeeping(turn);
        read.joined_terminal = terminal
            && read.budget_root().is_some_and(|root| {
                self.agent
                    .joined_subagent_dependencies
                    .get(&turn.turn_id)
                    .is_some_and(|join| {
                        join.child_turn_id == turn.turn_id
                            && join.child_agent_id == turn.agent_id
                            && join.budget_root.as_ref() == Some(root)
                    })
            });
    }

    #[cfg(test)]
    pub(crate) fn budget_completion_append_pending_for_tests(
        &self,
        root: &(String, String),
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.persistence
            .budget_completion_append_pending_for_tests(root, path, batch)
    }

    /// Allocates after actual accepted rows at the original path. A prepared
    /// worker frontier avoids another disk read; a CID-only allocator cannot
    /// supply another repository's reservation. MAX fails before mutation.
    fn original_transcript_next_sequence(
        &self,
        store: &crate::storage::transcript::AgentTranscriptStore,
        conversation_id: &str,
        prepared: Option<u64>,
    ) -> Result<u64> {
        let pending = self.persistence.pending_transcript_entries_at_path(
            &store.transcript_path(conversation_id)?,
            conversation_id,
        )?;
        let committed = prepared
            .map(Ok)
            .unwrap_or_else(|| next_transcript_sequence(store, conversation_id))?;
        pending.iter().try_fold(committed, |next, entry| {
            entry
                .sequence
                .checked_add(1)
                .map(|pending| next.max(pending))
                .ok_or_else(|| {
                    MezError::invalid_state("original transcript pending sequence is exhausted")
                })
        })
    }

    /// Provider terminal reads may bypass unrelated writes only when their live
    /// transcript has no outstanding mutation owner. Publication still rechecks
    /// the captured conversation, chronology frontier and compaction epoch.
    pub(crate) fn provider_bookkeeping_can_read_independently(
        &self,
        work: &crate::runtime::RuntimeAgentProviderPersistenceWork,
    ) -> bool {
        let Some(read) = &work.bookkeeping_read else {
            return false;
        };
        !work.is_actor_phase()
            && work.budget_claim.is_none()
            && work.fork_read.is_none()
            && work.issuance.unclaimed()
            && self
                .agent
                .agent_provider_persistence_generations
                .get(&work.turn.turn_id)
                .is_some_and(|owner| {
                    owner.generation == work.generation
                        && owner.issuance == work.issuance
                        && owner.matches_turn(&work.turn)
                })
            && self.provider_bookkeeping_read_is_clear(&work.turn, read)
    }

    pub(super) fn provider_bookkeeping_read_is_clear(
        &self,
        turn: &AgentTurnRecord,
        read: &RuntimeBookkeepingTranscriptReadWork,
    ) -> bool {
        let conversation = turn.conversation_id.as_str();
        let pane = &turn.pane_id;
        read.check_owner(self).is_ok()
            && !self.persistence.has_transcript_mutation(conversation)
            && !self
                .persistence
                .bookkeeping_pending_at(conversation, Some(&read.store))
            && self.terminal_handoff_writing_conversation() != Some(conversation)
            && !self.native_input_writing_for_conversation(conversation)
            && self
                .agent
                .replay_epoch_publications
                .range((pane.clone(), 0)..=(pane.clone(), u64::MAX))
                .next()
                .is_none()
    }

    /// Validate the original lateral offer before it can finalize a turn or
    /// propose an append. This is rejection only, never a retry grant.
    pub(crate) fn independent_provider_bookkeeping_conflicted(
        &self,
        outcome: &crate::runtime::RuntimeAgentProviderPersistenceOutcome,
    ) -> bool {
        !outcome.duplicate_delivery
            && !outcome.withdrawn_delivery
            && outcome.issuance.claimed()
            && self
                .agent
                .agent_provider_persistence_generations
                .get(&outcome.turn.turn_id)
                .is_some_and(|owner| {
                    owner.generation == outcome.generation
                        && owner.issuance == outcome.issuance
                        && owner.matches_turn(&outcome.turn)
                })
            && outcome
                .issuance
                .independent_read_invalidated()
                .is_some_and(|changed| {
                    changed
                        || outcome.bookkeeping_read.as_ref().is_none_or(|read| {
                            !self.provider_bookkeeping_read_is_clear(&outcome.turn, read)
                        })
                })
    }

    /// Claims ordered chronology candidates using current accepted pending rows.
    pub(crate) fn claim_bookkeeping_candidates(&mut self) -> Vec<RuntimeBookkeepingCandidateWork> {
        let canonical_writers = self.canonical_message_writing_conversations();
        self.persistence
            .claim_bookkeeping_candidates(&canonical_writers)
            .into_iter()
            .map(|candidate| self.bookkeeping_work_for_candidate(candidate))
            .collect()
    }

    /// Constructs a work packet from the same existing claimed owner in either
    /// adapter mode. Original completion reads remain immutable and separate.
    fn bookkeeping_work_for_candidate(
        &mut self,
        candidate: RuntimeBookkeepingCandidate,
    ) -> RuntimeBookkeepingCandidateWork {
        let mut read_capture_error = None;
        let read = if !candidate.read.frozen_completion
            && !candidate.read.reuse_terminal
            && self
                .agent_shell_store()
                .get(&candidate.turn.pane_id)
                .is_some_and(|session| session.session_id == candidate.turn.conversation_id)
        {
            match self
                .capture_bookkeeping_transcript_read(candidate.read.store.clone(), &candidate.turn)
            {
                Ok(mut read) => {
                    // Cleanup may already have moved or removed live context.
                    // Refresh archive/pending ownership, never the original
                    // producer's immutable occurrence selection.
                    read.occurrences.clone_from(&candidate.read.occurrences);
                    read.budget_root.clone_from(&candidate.read.budget_root);
                    read.joined_terminal = candidate.read.joined_terminal;
                    read.reuse_terminal = candidate.read.reuse_terminal;
                    read
                }
                Err(error) => {
                    read_capture_error = Some(Box::new(error));
                    candidate.read.clone()
                }
            }
        } else {
            candidate.read.clone()
        };
        let captured = if candidate.read.frozen_completion {
            Some(self.capture_completion_archive_read(&candidate))
        } else {
            None
        };
        let (completion_archive, completion_capture_error) = match captured {
            Some(Ok(archive)) => (Some(Box::new(archive)), None),
            Some(Err(error)) => (None, Some(Box::new(error))),
            None => (None, None),
        };
        let claim = self
            .persistence
            .bookkeeping_claim_identity(candidate.generation);
        RuntimeBookkeepingCandidateWork {
            candidate,
            read,
            completion_archive,
            completion_capture_error: read_capture_error.or(completion_capture_error),
            claim,
        }
    }

    /// Performs only the already-permitted synchronous checked persistence when
    /// no adapter services candidate work. Producer ownership is cached first;
    /// an I/O error retains the exact blocked candidate and propagates its type.
    pub(in crate::runtime::agent) fn complete_completion_candidate_inline(
        &mut self,
        generation: u64,
    ) -> Result<()> {
        if self.persistence.transcript_uses_adapter() {
            return Err(MezError::invalid_state(
                "inline completion persistence is not permitted in adapter mode",
            ));
        }
        if self
            .canonical_message_writing_conversations()
            .iter()
            .any(|conversation| {
                self.persistence
                    .bookkeeping_candidate_conversation(generation)
                    == Some(conversation.as_str())
            })
        {
            return Err(MezError::conflict(
                "original canonical message producer must finish before bookkeeping read",
            ));
        }
        let candidate = self
            .persistence
            .claim_bookkeeping_candidate_generation(generation)
            .ok_or_else(|| {
                MezError::invalid_state(
                    "original completion candidate is blocked or has an earlier owner",
                )
            })?;
        let work = self.bookkeeping_work_for_candidate(candidate);
        let history = work.execute();
        self.complete_bookkeeping_candidate(work, history)?;
        Ok(())
    }

    /// Accepts one checked candidate, preserving exact owner and append sequencing.
    pub(crate) fn complete_bookkeeping_candidate(
        &mut self,
        work: RuntimeBookkeepingCandidateWork,
        history: Result<(Vec<TranscriptEntry>, u64)>,
    ) -> Result<bool> {
        let Some(claim) = work.claim.as_ref() else {
            return Ok(false);
        };
        let Some(owner) = self
            .persistence
            .bookkeeping_candidate_for_claim(work.candidate.generation, claim)
        else {
            return Ok(false);
        };
        let frozen = owner.read.frozen_completion;
        let same_candidate = owner.turn == work.candidate.turn
            && owner.read == work.candidate.read
            && owner.persistence_key == work.candidate.persistence_key
            && owner.entries == work.candidate.entries
            && owner.directory == work.candidate.directory
            && owner.terminal_append_required == work.candidate.terminal_append_required
            && owner.ordinary_mcp_append == work.candidate.ordinary_mcp_append
            && owner.detached_native_diagnostic == work.candidate.detached_native_diagnostic
            && owner.checked_source == work.candidate.checked_source;
        let still_bound = !frozen
            && self
                .agent_shell_store()
                .get(&owner.turn.pane_id)
                .is_some_and(|session| session.session_id == owner.turn.conversation_id);
        let checked = history.and_then(|(history, sequence)| {
            if let Some(error) = &work.completion_capture_error {
                return Err((**error).clone());
            }
            if !same_candidate || (frozen && work.read != owner.read) {
                return Err(MezError::invalid_state(
                    "completion worker read differs from frozen candidate owner",
                ));
            }
            let observation = if frozen {
                let archive = work.completion_archive.as_ref().ok_or_else(|| {
                    MezError::invalid_state("original archive admission fence is missing")
                })?;
                Some(archive.validate(self, &work.read, &history, sequence)?)
            } else {
                None
            };
            if !frozen && still_bound {
                work.read.check_owner(self)?;
            }
            Ok((history, sequence, observation))
        });
        let checked = checked.and_then(|(history, sequence, observation)| {
            if let (Some(archive), Some(observation)) = (&work.completion_archive, &observation) {
                self.persistence.observe_checked_transcript_read(
                    &archive.stamp,
                    observation.committed_through,
                )?;
            }
            Ok((history, sequence, observation))
        });
        let Some(mut candidate) = self
            .persistence
            .take_bookkeeping_candidate_for_claim(work.candidate.generation, claim)
        else {
            return Ok(false);
        };
        let (history, sequence, observation) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                return self.block_bookkeeping_after_error(candidate, error);
            }
        };
        let turn = candidate.turn.clone();
        let next = if let Some(observation) = &observation {
            observation
                .logical_through
                .checked_add(1)
                .map(crate::runtime::persistence::RuntimeTranscriptNextSequence::Next)
                .unwrap_or(crate::runtime::persistence::RuntimeTranscriptNextSequence::Exhausted)
        } else {
            match self.original_transcript_next_sequence(
                &candidate.read.store,
                &turn.conversation_id,
                Some(sequence),
            ) {
                Ok(sequence) => {
                    crate::runtime::persistence::RuntimeTranscriptNextSequence::Next(sequence)
                }
                Err(error) => {
                    return self.block_bookkeeping_after_error(candidate, error);
                }
            }
        };
        let first_sequence = match next {
            crate::runtime::persistence::RuntimeTranscriptNextSequence::Next(sequence) => {
                Some(sequence)
            }
            _ => None,
        };
        let mut projection = candidate.entries.clone();
        if first_sequence == Some(1)
            && let Some(directory) = &candidate.directory
        {
            projection.insert(0, directory.clone());
        }
        let (mut entries, source_through) = if frozen {
            match Self::new_completion_transcript_entries(projection, &history, next) {
                Ok(entries) => entries,
                Err(error) => {
                    return self.block_bookkeeping_after_error(candidate, error);
                }
            }
        } else {
            let entries = match Self::new_runtime_transcript_entries(
                projection,
                &history,
                first_sequence.unwrap_or(sequence),
            ) {
                Ok(entries) => entries,
                Err(error) => {
                    return self.block_bookkeeping_after_error(candidate, error);
                }
            };
            (entries, 0)
        };
        let admission = if candidate.read.frozen_completion {
            Self::check_detached_terminal_compaction_handoff_admission(&history, &mut entries)
        } else {
            self.check_terminal_compaction_handoff_admission(&turn, &history, &mut entries)
        };
        if let Err(error) = admission {
            return self.block_bookkeeping_after_error(candidate, error);
        }
        let physical = if candidate.checked_source.is_some() {
            let source = match crate::storage::transcript::TranscriptPrefixExpectation::capture(
                &turn.conversation_id,
                history
                    .iter()
                    .filter(|row| row.sequence <= source_through)
                    .chain(entries.iter()),
            ) {
                Ok(source) => source,
                Err(error) => {
                    return self.block_bookkeeping_after_error(
                        candidate,
                        crate::error::MezError::from(error),
                    );
                }
            };
            let path = match candidate.read.store.transcript_path(&turn.conversation_id) {
                Ok(path) => path,
                Err(error) => {
                    return self.block_bookkeeping_after_error(
                        candidate,
                        crate::error::MezError::from(error),
                    );
                }
            };
            Some(RuntimeTranscriptPrefixReceipt::new(
                candidate.read.store.clone(),
                source,
                path,
            ))
        } else {
            None
        };
        if entries.is_empty() {
            if let (Some(source), Some(physical)) = (&candidate.checked_source, physical)
                && let Err(error) = source.accept(physical)
            {
                return self.block_bookkeeping_after_error(candidate, error);
            }
            // There is no append callback to reopen deferred checks here.
            self.note_request_stall_settlement();
            return Ok(true);
        }
        let store = candidate.read.store.clone();
        let path = match store.transcript_path(&turn.conversation_id) {
            Ok(path) => path,
            Err(error) => {
                return self
                    .block_bookkeeping_after_error(candidate, crate::error::MezError::from(error));
            }
        };
        if frozen && !self.persistence.transcript_uses_adapter() {
            let appended =
                self.append_transcript_with_admission_observation(&store, &entries, true);
            if let Err(error) = appended {
                return self.block_bookkeeping_after_error(candidate, error);
            }
            if let Some(source) = &candidate.checked_source {
                source.observe_append_settlement();
            }
        } else if frozen {
            let batch = match candidate.append_proposal_for(&entries) {
                Ok(batch) => batch,
                Err(error) => {
                    return self.block_bookkeeping_after_error(candidate, error);
                }
            };
            let receipt = (!candidate.terminal_append_required)
                .then_some(candidate.checked_source.as_ref())
                .flatten()
                .map(|source| (source.clone(), store.clone(), path.clone(), batch.clone()));
            if let Err(error) = self.persistence.queue_checked_completion_transcript(
                RuntimeSideEffect::PersistTranscriptEntries { path, store, batch },
            ) {
                return self.block_bookkeeping_after_error(candidate, error);
            }
            if let Some((source, store, path, batch)) = receipt {
                self.persistence.retain_completion_append(
                    candidate.required_terminal_archive_root().cloned(),
                    Some(source),
                    store,
                    path,
                    batch,
                );
            }
        } else {
            let batch = match candidate.append_proposal_for(&entries) {
                Ok(batch) => batch,
                Err(error) => {
                    return self.block_bookkeeping_after_error(candidate, error);
                }
            };
            if candidate.read.joined_terminal
                && !candidate.terminal_append_required
                && let Some(root) = candidate.required_terminal_archive_root()
            {
                self.persistence.retain_completion_append(
                    Some(root.clone()),
                    None,
                    store.clone(),
                    path.clone(),
                    batch.clone(),
                );
            }
            self.persistence
                .queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                    path,
                    store,
                    batch,
                });
        }
        if candidate.terminal_append_required && self.persistence.transcript_uses_adapter() {
            candidate.awaiting_terminal_append = true;
            self.persistence
                .retain_terminal_bookkeeping_candidate(candidate.clone());
        }
        // A diagnostic append is not publication of the original execution.
        if !candidate.detached_native_diagnostic {
            self.agent
                .agent_persisted_execution_transcripts
                .insert(candidate.persistence_key.clone());
        }
        if still_bound && !work.read.frozen_completion {
            self.agent_shell_store_mut()
                .record_transcript_append(&turn.pane_id, &entries)?;
            self.record_pane_transcript_ref(
                &turn.pane_id,
                format!("transcript:{}:{}", turn.pane_id, turn.conversation_id),
            )?;
        }
        if first_sequence == Some(1)
            && self.persistence.transcript_uses_adapter()
            && let Err(error) =
                self.queue_saved_session_retention_operation(current_unix_seconds().max(1), false)
        {
            return self.block_bookkeeping_after_error(candidate, error);
        }
        if let (Some(source), Some(physical)) = (&candidate.checked_source, physical)
            && let Err(error) = source.accept(physical)
        {
            return self.block_bookkeeping_after_error(candidate, error);
        }
        if candidate.detached_native_diagnostic && !self.persistence.transcript_uses_adapter() {
            self.retire_archived_detached_action_receipts();
        }
        Ok(true)
    }

    /// Recheck original receipts after checked append settlement. Each owner
    /// requires its own witness; external transport cleanup remains independent.
    pub(in crate::runtime) fn retire_archived_detached_action_receipts(&mut self) {
        self.retire_archived_detached_budget_shell_receipts();
        self.retire_archived_detached_budget_external_receipts();
        self.retire_archived_detached_sqlite_receipts();
    }

    /// Keeps the exact immutable payload and first typed gate failure. Optional
    /// error paint cannot replace that primary kind/flags or target a frozen C2.
    fn block_bookkeeping_after_error(
        &mut self,
        mut candidate: RuntimeBookkeepingCandidate,
        error: MezError,
    ) -> Result<bool> {
        if let Some(source) = &candidate.checked_source {
            source.fail(&error);
        }
        let primary = candidate
            .failure
            .get_or_insert_with(|| Box::new(error))
            .as_ref()
            .clone();
        if !candidate.read.frozen_completion
            && let Err(publication) = self.append_agent_error_text_to_terminal_buffer(
                &candidate.turn.pane_id,
                &format!(
                    "agent: transcript bookkeeping blocked: {}",
                    primary.message()
                ),
            )
        {
            candidate
                .publication_failure
                .get_or_insert_with(|| Box::new(publication));
        }
        let detached_native_diagnostic = candidate.detached_native_diagnostic;
        // A standalone reuse read owes history only to its own conversation.
        // An independently checked completion source still owns its existing
        // required-failure policy, even when it belongs to a reuse iteration.
        let local_reuse_failure =
            candidate.read.reuse_terminal && candidate.checked_source.is_none();
        if local_reuse_failure {
            self.persistence.quarantine_reuse_history(
                &candidate.turn.conversation_id,
                MezError::invalid_state(format!(
                    "original reuse archive could not be checked: {}; start a fresh conversation",
                    primary.message()
                )),
            );
        }
        self.persistence.block_bookkeeping_candidate(candidate);
        if !detached_native_diagnostic && !local_reuse_failure {
            self.record_completion_archive_failure(&primary);
        }
        Err(primary)
    }

    /// Returns checked new rows and the minimal inclusive source frontier,
    /// including the earliest actual row satisfying each deduplicated fact.
    /// Duplicates require no successor slot; conflicting attribution and exhausted
    /// allocation fail. A valid final MAX row cannot be followed by MAX+1.
    fn new_completion_transcript_entries(
        entries: Vec<TranscriptEntry>,
        existing: &[TranscriptEntry],
        mut next: crate::runtime::persistence::RuntimeTranscriptNextSequence,
    ) -> Result<(Vec<TranscriptEntry>, u64)> {
        use crate::runtime::persistence::RuntimeTranscriptNextSequence;
        use mez_agent::transcript::TranscriptPeerStateRecord;

        let mut identities = BTreeMap::<_, BTreeMap<_, u64>>::new();
        let mut original_producers = BTreeMap::new();
        let mut peer_sources = BTreeMap::new();
        for row in existing {
            if row.role == TranscriptRole::System
                && let Some(record) =
                    mez_agent::transcript::TranscriptContextRecord::from_transcript_content(
                        &row.content,
                    )?
            {
                original_producers.insert(
                    record.record().occurrence_id(),
                    (&row.turn_id, &row.agent_id, &row.pane_id),
                );
                if let Some(sequence) = peer_source_sequence(record.event()) {
                    let id = record.record().occurrence_id();
                    if peer_sources.insert(id, (row.clone(), sequence)).is_some() {
                        return Err(MezError::conflict("peer source has multiple original rows"));
                    }
                }
            }
            identities
                .entry(canonical_transcript_entry_identity(row))
                .or_default()
                .entry((
                    row.conversation_id.clone(),
                    row.agent_id.clone(),
                    row.pane_id.clone(),
                ))
                .and_modify(|sequence| *sequence = (*sequence).min(row.sequence))
                .or_insert(row.sequence);
        }
        let mut result = Vec::new();
        let mut through = 0u64;
        for mut entry in entries {
            let peer = if entry.role == TranscriptRole::System {
                TranscriptPeerStateRecord::from_transcript_content(&entry.content)?
            } else {
                None
            };
            let original_peer = peer
                .as_ref()
                .and_then(|control| peer_sources.get(&control.state().occurrence()));
            if let (Some(control), Some((source, sequence))) = (&peer, original_peer) {
                if *sequence != control.state().sequence()
                    || source.conversation_id != entry.conversation_id
                    || source.agent_id != entry.agent_id
                    || source.pane_id != entry.pane_id
                {
                    return Err(MezError::conflict(
                        "peer lifecycle revision changed its original source or actor",
                    ));
                }
                // Candidate projection can see a provisional copy attributed to
                // this turn. Only the accepted source row owns the control.
                entry.turn_id.clone_from(&source.turn_id);
            }
            let identity = canonical_transcript_entry_identity(&entry);
            if !identities.contains_key(&identity)
                && entry.role == TranscriptRole::System
                && let Some(control) =
                    mez_agent::transcript::TranscriptExecutionStateRecord::from_transcript_content(
                        &entry.content,
                    )?
                && control.state().members().iter().any(|(id, _)| {
                    original_producers.get(id).is_some_and(|producer| {
                        *producer != (&entry.turn_id, &entry.agent_id, &entry.pane_id)
                    })
                })
            {
                return Err(MezError::conflict(
                    "execution lifecycle revision changed its original producer",
                ));
            }
            let attribution = (
                entry.conversation_id.clone(),
                entry.agent_id.clone(),
                entry.pane_id.clone(),
            );
            if let Some(owners) = identities.get(&identity) {
                // MCP catalog snapshots intentionally share a conversation-wide
                // identity across turns. Current execution/user facts do not:
                // matching content cannot adopt another actual actor or pane.
                if !identity.0.is_empty() && owners.keys().any(|owner| owner != &attribution) {
                    return Err(MezError::conflict(
                        "original completion row has conflicting actor attribution",
                    ));
                }
                if let Some(sequence) = owners.values().min() {
                    through = through.max(*sequence);
                }
                continue;
            }
            let RuntimeTranscriptNextSequence::Next(sequence) = next else {
                return Err(MezError::invalid_state(
                    "completion transcript sequence is exhausted or unknown",
                ));
            };
            if let Some((source, _)) = original_peer {
                if source.sequence >= sequence {
                    return Err(MezError::conflict(
                        "peer lifecycle control precedes its source",
                    ));
                }
                through = through.max(source.sequence);
            }
            identities.insert(identity, BTreeMap::from([(attribution, sequence)]));
            entry.sequence = sequence;
            if entry.role == TranscriptRole::System
                && let Some(record) =
                    mez_agent::transcript::TranscriptContextRecord::from_transcript_content(
                        &entry.content,
                    )?
                && let Some(peer_sequence) = peer_source_sequence(record.event())
                && peer_sources
                    .insert(
                        record.record().occurrence_id(),
                        (entry.clone(), peer_sequence),
                    )
                    .is_some()
            {
                return Err(MezError::conflict("peer source has multiple original rows"));
            }
            through = through.max(sequence);
            next = sequence
                .checked_add(1)
                .map(RuntimeTranscriptNextSequence::Next)
                .unwrap_or(RuntimeTranscriptNextSequence::Exhausted);
            result.push(entry);
        }
        Ok((result, through))
    }

    /// Captures pending receipts only at this original transcript path. Invalid
    /// ownership fails instead of borrowing equal-CID replacement-store rows.
    /// Wraps ONLY existing permitted synchronous writes. Invalidate old reads
    /// before I/O; confirm a frontier only after actual append success. The one
    /// optional retry requires the store's definite-precommit proof and repeats
    /// only the identical local append, never execution or an ambiguous effect.
    pub(in crate::runtime) fn append_transcript_with_admission_observation(
        &mut self,
        store: &crate::storage::transcript::AgentTranscriptStore,
        entries: &[TranscriptEntry],
        retry_precommit_once: bool,
    ) -> Result<usize> {
        let Some(first) = entries.first() else {
            return Ok(0);
        };
        let path = store.transcript_path(&first.conversation_id)?;
        self.persistence
            .invalidate_transcript_admission_at_path(&path, &first.conversation_id);
        let result = match store.append_many(entries) {
            Err(error) if retry_precommit_once && error.local_transcript_precommit_retryable() => {
                store.append_many(entries)
            }
            result => result,
        };
        if result.is_ok()
            && let Some(last) = entries.last()
        {
            self.persistence.observe_committed_transcript_at_path(
                &path,
                &first.conversation_id,
                last.sequence,
            );
        }
        result.map_err(crate::error::MezError::from)
    }

    /// Installs an empty projection behind the normal checked bookkeeping fence.
    #[cfg(test)]
    pub(crate) fn queue_empty_bookkeeping_candidate_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<()> {
        let store = self
            .agent_turn_transcript_store(&turn.turn_id)
            .ok_or_else(|| MezError::invalid_state("test turn has no original transcript store"))?;
        let read = self.capture_bookkeeping_transcript_read(store, turn)?;
        self.persistence
            .queue_bookkeeping_candidate(RuntimeBookkeepingCandidate {
                generation: 0,
                checked_source: None,
                turn: turn.clone(),
                read,
                persistence_key: (turn.conversation_id.clone(), turn.turn_id.clone()),
                entries: Vec::new(),
                append_proposal: None,
                terminal_append_required: false,
                ordinary_mcp_append: false,
                detached_native_diagnostic: false,
                awaiting_terminal_append: false,
                directory: None,
                blocked: false,
                failure: None,
                publication_failure: None,
            });
        Ok(())
    }

    /// Captures the current transcript owner and pending receipts for checked bookkeeping.
    pub(crate) fn capture_bookkeeping_transcript_read(
        &self,
        store: crate::storage::transcript::AgentTranscriptStore,
        turn: &AgentTurnRecord,
    ) -> Result<RuntimeBookkeepingTranscriptReadWork> {
        let pending = self.persistence.pending_transcript_entries_at_path(
            &store.transcript_path(&turn.conversation_id)?,
            &turn.conversation_id,
        )?;
        let committed_prefix_required =
            self.agent_shell_store()
                .get(&turn.pane_id)
                .is_some_and(|session| {
                    session.transcript_entries
                        > pending
                            .iter()
                            .map(|entry| entry.sequence)
                            .collect::<std::collections::BTreeSet<_>>()
                            .len() as u64
                });
        let budget_root = self.capture_bookkeeping_budget_root(turn, &store);
        Ok(RuntimeBookkeepingTranscriptReadWork {
            store,
            conversation_id: turn.conversation_id.clone(),
            pane_id: turn.pane_id.clone(),
            turn_id: turn.turn_id.clone(),
            budget_root,
            joined_terminal: false,
            reuse_terminal: false,
            transcript_entries: self
                .agent_shell_store()
                .get(&turn.pane_id)
                .map_or(0, |session| session.transcript_entries),
            transcript_high_water: self
                .agent_shell_store()
                .get(&turn.pane_id)
                .map_or(0, |session| session.transcript_high_water),
            compaction_epoch: self.agent_compaction_epoch(&turn.pane_id),
            committed_prefix_required,
            pending,
            occurrences: self
                .agent_turn_contexts()
                .get(&turn.turn_id)
                .map(|context| {
                    context
                        .chronology()
                        .iter()
                        .map(|event| event.record().occurrence_id())
                        .collect()
                })
                .unwrap_or_default(),
            frozen_completion: false,
        })
    }

    /// Runs the persist runtime agent turn execution transcript operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn persist_runtime_agent_turn_execution_transcript(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<usize> {
        self.persist_runtime_agent_turn_execution_transcript_with_read(turn, execution, None)
    }

    /// Captures the original directory bytes while the admitted group still
    /// owns its pane. Retirement must not sample a replacement working directory.
    /// Freezes original-target pending ownership before physical dispatch. The
    /// generic legacy read keeps its CID semantics; completion never labels
    /// different-store rows as part of this original archive.
    pub(in crate::runtime::agent) fn capture_completion_transcript_read(
        &self,
        store: crate::storage::transcript::AgentTranscriptStore,
        turn: &AgentTurnRecord,
    ) -> Result<RuntimeBookkeepingTranscriptReadWork> {
        let path = store.transcript_path(&turn.conversation_id)?;
        let mut read = self.capture_bookkeeping_transcript_read(store, turn)?;
        read.pending = self
            .persistence
            .pending_transcript_entries_at_path(&path, &turn.conversation_id)?;
        let pending = read
            .pending
            .iter()
            .map(|entry| entry.sequence)
            .collect::<std::collections::BTreeSet<_>>()
            .len() as u64;
        read.committed_prefix_required = read.transcript_entries > pending;
        Ok(read.freeze_completion())
    }

    /// Captures the original directory bytes while the admitted group still
    /// owns its pane. Retirement must not sample a replacement working directory.
    pub(in crate::runtime::agent) fn capture_completion_directory_entry(
        &self,
        turn: &AgentTurnRecord,
    ) -> Option<TranscriptEntry> {
        self.runtime_session_directory_transcript_entry(
            &turn.conversation_id,
            1,
            current_unix_seconds().max(1),
            turn,
        )
    }

    /// Projects canonical original-turn context into one immutable handoff
    /// candidate before backing is moved or cleared. Placeholder row sequences
    /// are assigned by the existing checked append owner, not by this producer.
    pub(in crate::runtime::agent) fn completion_bookkeeping_candidate(
        &self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        read: RuntimeBookkeepingTranscriptReadWork,
        directory: Option<TranscriptEntry>,
    ) -> Result<RuntimeBookkeepingCandidate> {
        Self::completion_bookkeeping_candidate_from_projection(
            turn,
            execution,
            read,
            directory,
            RuntimeTranscriptProjection::live(self, &turn.turn_id),
        )
    }

    /// Builds a fresh immutable candidate from actual original context and
    /// metadata, including moved backing. No live map is sampled by this path.
    pub(in crate::runtime::agent) fn completion_bookkeeping_candidate_from_projection(
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        read: RuntimeBookkeepingTranscriptReadWork,
        directory: Option<TranscriptEntry>,
        source: RuntimeTranscriptProjection<'_>,
    ) -> Result<RuntimeBookkeepingCandidate> {
        if execution.request.turn_id != turn.turn_id || execution.request.agent_id != turn.agent_id
        {
            return Err(MezError::invalid_state(
                "completion snapshot differs from original execution",
            ));
        }
        if source.context.is_none() {
            return Err(MezError::invalid_state(
                "completion snapshot lost its original context",
            ));
        }
        source.validate_store(&read.store)?;
        let entries = source.entries_for_execution(
            &turn.conversation_id,
            2,
            current_unix_seconds().max(1),
            turn,
            execution,
        )?;
        let candidate = RuntimeBookkeepingCandidate {
            generation: 0,
            checked_source: None,
            turn: turn.clone(),
            read: read.freeze_completion(),
            persistence_key: (turn.conversation_id.clone(), turn.turn_id.clone()),
            entries,
            append_proposal: None,
            ordinary_mcp_append: false,
            terminal_append_required: source.requires_terminal_append(
                &turn.conversation_id,
                execution.final_turn
                    || matches!(
                        execution.terminal_state,
                        mez_agent::AgentTurnState::Completed
                            | mez_agent::AgentTurnState::Failed
                            | mez_agent::AgentTurnState::Interrupted
                    ),
            )?,
            detached_native_diagnostic: false,
            awaiting_terminal_append: false,
            directory,
            blocked: false,
            failure: None,
            publication_failure: None,
        };
        candidate.completion_snapshot_bytes()?;
        Ok(candidate)
    }

    /// Builds an ungrouped reference to a late result. It cannot complete a
    /// native call, revise the interruption, or supply execution authority.
    pub(in crate::runtime::agent) fn detached_native_bookkeeping_candidate(
        turn: &AgentTurnRecord,
        read: RuntimeBookkeepingTranscriptReadWork,
        outcome: &crate::runtime::RuntimeNativeShellOutcome,
    ) -> Result<RuntimeBookkeepingCandidate> {
        if outcome.turn_id != turn.turn_id {
            return Err(MezError::conflict("late shell result has a foreign turn"));
        }
        fn capture(value: &str) -> (&str, bool) {
            const MAX_BYTES: usize = 32 * 1024;
            let end = value.floor_char_boundary(MAX_BYTES.min(value.len()));
            (&value[..end], end < value.len())
        }
        let evidence = match &outcome.result {
            Ok(output) if !outcome.capability_probe_only => {
                let (stdout, stdout_clipped) = capture(&output.stdout);
                let (stderr, stderr_clipped) = capture(&output.stderr);
                serde_json::json!({
                    "exit_code": output.exit_code, "signal": output.signal,
                    "timed_out": output.timed_out, "interrupted": output.interrupted,
                    "stdout": stdout, "stderr": stderr,
                    "stdout_clipped": stdout_clipped, "stderr_clipped": stderr_clipped,
                })
            }
            Ok(_) => serde_json::json!({"capability_probe_completed": true}),
            Err(_) => serde_json::json!({"executor_failed": true, "effects_uncertain": true}),
        };
        let content = serde_json::json!({
            "action_id": outcome.action_id, "attempt": outcome.marker,
            "automatic_replay": false, "result": evidence,
            "direct_workload_cleanup_verified": outcome.direct_workload_cleanup_verified,
        })
        .to_string();
        let source = ContextSourceKind::TranscriptTool;
        let label = "late native shell result after interruption";
        let block = mez_agent::ContextBlock::reference_event(source, label, content.clone());
        let record = mez_agent::ContextBlockRecord::allocate(&block)?;
        let event = TranscriptContextEvent::execution_block(source, label, content)
            .ok_or_else(|| MezError::invalid_state("late shell evidence cannot be encoded"))?;
        let entry = TranscriptEntry {
            conversation_id: turn.conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: current_unix_seconds().max(1),
            role: TranscriptRole::System,
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            content: mez_agent::transcript::TranscriptContextRecord::new(event, record, None)?
                .to_transcript_content()?,
        };
        Ok(RuntimeBookkeepingCandidate {
            ordinary_mcp_append: false,
            generation: 0,
            checked_source: None,
            turn: turn.clone(),
            read,
            persistence_key: (turn.conversation_id.clone(), turn.turn_id.clone()),
            entries: vec![entry],
            append_proposal: None,
            terminal_append_required: true,
            detached_native_diagnostic: true,
            awaiting_terminal_append: false,
            directory: None,
            blocked: false,
            failure: None,
            publication_failure: None,
        })
    }

    /// Builds an archive receipt for a genuine late external result. It is
    /// SYSTEM metadata, not a context event or provider tool result. No remote
    /// content, arguments, transport state, paths, or error text are persisted.
    pub(in crate::runtime::agent) fn detached_external_bookkeeping_candidate(
        turn: &AgentTurnRecord,
        read: RuntimeBookkeepingTranscriptReadWork,
        outcome: &crate::runtime::RuntimeApprovedExternalActionOutcome,
    ) -> Result<RuntimeBookkeepingCandidate> {
        if outcome.turn_id != turn.turn_id {
            return Err(MezError::conflict(
                "late external result has a foreign turn",
            ));
        }
        let disposition = match &outcome.result {
            Ok(result) => serde_json::json!({
                "action_status": runtime_action_status_name(result.status),
                "executor_error": result.is_error,
                "mcp_tool_error": (result.action_type == "mcp_call").then(|| {
                    result.structured_content_json.as_deref()
                        .and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
                        .and_then(|content| content.get("is_error")?.as_bool())
                }).flatten(),
            }),
            Err(_) => serde_json::json!({"executor_error": true}),
        };
        let content = format!(
            "[late external action result after interruption/v1]{}",
            serde_json::json!({
                "action_id": outcome.action_id,
                "attempt": outcome.attempt,
                "automatic_replay": false,
                "local_result": disposition,
            }),
        );
        let entry = TranscriptEntry {
            conversation_id: turn.conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: current_unix_seconds().max(1),
            role: TranscriptRole::System,
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            content,
        };
        Ok(RuntimeBookkeepingCandidate {
            ordinary_mcp_append: false,
            generation: 0,
            checked_source: None,
            turn: turn.clone(),
            read,
            persistence_key: (turn.conversation_id.clone(), turn.turn_id.clone()),
            entries: vec![entry],
            append_proposal: None,
            terminal_append_required: true,
            detached_native_diagnostic: true,
            awaiting_terminal_append: false,
            directory: None,
            blocked: false,
            failure: None,
            publication_failure: None,
        })
    }

    /// A late SQLite result is local archive metadata, not an action result for
    /// provider replay. A failed executor may have committed a partial effect.
    pub(super) fn detached_sqlite_bookkeeping_candidate(
        turn: &AgentTurnRecord,
        read: RuntimeBookkeepingTranscriptReadWork,
        outcome: &crate::runtime::RuntimeAgentProviderPersistenceOutcome,
    ) -> RuntimeBookkeepingCandidate {
        let results = outcome
            .memory_results
            .iter()
            .chain(&outcome.issue_results)
            .map(|(index, result)| {
                serde_json::json!({
                    "ordinal": index, "status": runtime_action_status_name(result.status),
                    "executor_error": result.is_error,
                })
            })
            .collect::<Vec<_>>();
        let content = format!(
            "[late SQLite action result after interruption/v1]{}",
            serde_json::json!({
                "generation": outcome.generation, "automatic_replay": false,
                "results": results,
                "failed_ordinal": outcome.execution_failure.as_ref().map(|failure| failure.result_index),
            })
        );
        RuntimeBookkeepingCandidate {
            generation: 0,
            checked_source: None,
            turn: turn.clone(),
            read,
            persistence_key: (turn.conversation_id.clone(), turn.turn_id.clone()),
            entries: vec![TranscriptEntry {
                conversation_id: turn.conversation_id.clone(),
                sequence: 1,
                created_at_unix_seconds: current_unix_seconds().max(1),
                role: TranscriptRole::System,
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                pane_id: turn.pane_id.clone(),
                content,
            }],
            append_proposal: None,
            ordinary_mcp_append: false,
            terminal_append_required: true,
            detached_native_diagnostic: true,
            awaiting_terminal_append: false,
            directory: None,
            blocked: false,
            failure: None,
            publication_failure: None,
        }
    }

    /// Enrolls an ordinary checked append on the supplied fixture destination.
    #[cfg(test)]
    pub(crate) fn queue_sqlite_archive_test_predecessor(
        &mut self,
        turn: &AgentTurnRecord,
        store: crate::storage::transcript::AgentTranscriptStore,
        outcome: &crate::runtime::RuntimeAgentProviderPersistenceOutcome,
    ) {
        let read = self
            .capture_completion_transcript_read(store, turn)
            .unwrap();
        let mut candidate = Self::detached_sqlite_bookkeeping_candidate(turn, read, outcome);
        candidate.detached_native_diagnostic = false;
        candidate.entries[0].role = TranscriptRole::System;
        candidate.entries[0].content = "archive ordering fixture predecessor".into();
        self.persistence
            .retain_completion_bookkeeping_candidate(candidate)
            .unwrap();
    }

    /// Adds fixed-schema safe runtime evidence through the existing typed SYSTEM
    /// execution format. The caller supplies only actor identity/stage/kind facts,
    /// never raw exception strings or unprojectable output. Existing immutable
    /// candidates are cloned by their group owner before adding changed facts.
    /// A retained record belongs to this exact unchanged evidence proposal;
    /// new proposals allocate once and return their record to the group owner.
    pub(in crate::runtime::agent) fn append_completion_settlement_evidence(
        candidate: &mut RuntimeBookkeepingCandidate,
        group: &mez_agent::ContextExecutionGroupId,
        content: String,
        retained: Option<mez_agent::ContextBlockRecord>,
    ) -> Result<mez_agent::ContextBlockRecord> {
        let block = mez_agent::ContextBlock::evidence_event(
            ContextSourceKind::CommittedEvidence,
            "completion settlement evidence v1",
            content.clone(),
        );
        let record = match retained {
            Some(record) => record.restored(&block)?,
            None => mez_agent::ContextBlockRecord::allocate(&block)?,
        };
        let sequence = u64::try_from(candidate.entries.len())
            .ok()
            .and_then(|count| count.checked_add(2))
            .ok_or_else(|| MezError::invalid_state("completion evidence sequence exhausted"))?;
        let entry = TranscriptEntry {
            conversation_id: candidate.turn.conversation_id.clone(),
            sequence,
            created_at_unix_seconds: current_unix_seconds().max(1),
            role: TranscriptRole::System,
            turn_id: candidate.turn.turn_id.clone(),
            agent_id: candidate.turn.agent_id.clone(),
            pane_id: candidate.turn.pane_id.clone(),
            content: mez_agent::transcript::TranscriptSettlementAudit::encode(
                group.clone(),
                record,
                content,
            )?,
        };
        entry.validate()?;
        candidate.entries.push(entry);
        Ok(record)
    }

    /// Accepts worker-checked chronology and sequence evidence before queuing an append.
    /// The synchronous path is retained for callers without prepared worker history.
    pub(crate) fn persist_runtime_agent_turn_execution_transcript_with_read(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        prepared: Option<(
            RuntimeBookkeepingTranscriptReadWork,
            Vec<TranscriptEntry>,
            u64,
        )>,
    ) -> Result<usize> {
        self.persist_turn_transcript(turn, execution, prepared, None)
    }

    /// Hands the withdrawn phase's original store and frontier to bookkeeping.
    pub(super) fn queue_withdrawn_reuse_transcript(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        read: RuntimeBookkeepingTranscriptReadWork,
    ) -> Result<usize> {
        read.check_owner(self)?;
        if !self.persistence.transcript_uses_adapter()
            || !self.reuse_loop_owns_bookkeeping(turn)
            || self.agent_turn_transcript_store(&turn.turn_id).as_ref() != Some(&read.store)
        {
            return Err(MezError::conflict("original reuse archive owner changed"));
        }
        self.persist_turn_transcript(turn, execution, None, Some(read))
    }

    fn persist_turn_transcript(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        prepared: Option<(
            RuntimeBookkeepingTranscriptReadWork,
            Vec<TranscriptEntry>,
            u64,
        )>,
        withdrawn_read: Option<RuntimeBookkeepingTranscriptReadWork>,
    ) -> Result<usize> {
        // This legacy API returns a count, never a completion handoff receipt.
        // The original group owner exclusively admits its frozen target/policy
        // at continuation/finalization/forced-retirement boundaries instead.
        if self.completion_owns_transcript_policy(&turn.turn_id) {
            return Ok(0);
        }
        let Some((session_conversation_id, _)) = self
            .agent_shell_store()
            .get(&turn.pane_id)
            .map(|session| (session.session_id.clone(), session.ephemeral))
        else {
            return Ok(0);
        };
        if session_conversation_id != turn.conversation_id {
            return Err(MezError::invalid_state(
                "agent turn conversation no longer owns transcript target",
            ));
        }
        let conversation_id = turn.conversation_id.clone();
        self.record_runtime_agent_patch_results(&conversation_id, execution);
        if self.agent_turn_transcript_is_ephemeral(turn) {
            return Ok(0);
        }
        let store = if let Some((read, _, _)) = &prepared {
            RuntimeTranscriptProjection::live(self, &turn.turn_id).validate_store(&read.store)?;
            Some(read.store.clone())
        } else {
            self.agent_turn_transcript_store(&turn.turn_id)
        };
        let Some(store) = store else {
            return Ok(0);
        };
        let persistence_key = (conversation_id.clone(), turn.turn_id.clone());
        let terminal = matches!(
            execution.terminal_state,
            mez_agent::AgentTurnState::Completed
                | mez_agent::AgentTurnState::Failed
                | mez_agent::AgentTurnState::Interrupted
        );
        if prepared.is_none() && self.persistence.transcript_uses_adapter() {
            let mut read = match withdrawn_read {
                Some(read) => read,
                None => self.capture_bookkeeping_transcript_read(store.clone(), turn)?,
            };
            self.qualify_joined_terminal_read(&mut read, turn, terminal);
            let timestamp = current_unix_seconds().max(1);
            let entries = self.runtime_transcript_entries_for_execution(
                &conversation_id,
                2,
                timestamp,
                turn,
                execution,
            )?;
            let directory = self.runtime_session_directory_transcript_entry(
                &conversation_id,
                1,
                timestamp,
                turn,
            );
            self.persistence
                .queue_bookkeeping_candidate(RuntimeBookkeepingCandidate {
                    generation: 0,
                    checked_source: None,
                    turn: turn.clone(),
                    read,
                    persistence_key,
                    entries,
                    append_proposal: None,
                    ordinary_mcp_append: false,
                    terminal_append_required: (terminal && self.reuse_loop_owns_bookkeeping(turn))
                        || RuntimeTranscriptProjection::live(self, &turn.turn_id)
                            .requires_terminal_append(
                                &conversation_id,
                                execution.final_turn || terminal,
                            )?,
                    detached_native_diagnostic: false,
                    awaiting_terminal_append: false,
                    directory,
                    blocked: false,
                    failure: None,
                    publication_failure: None,
                });
            return Ok(0);
        }
        let (mut read, existing_entries, prepared_sequence) =
            if let Some((read, entries, sequence)) = prepared {
                (read, entries, Some(sequence))
            } else {
                let read = self.capture_bookkeeping_transcript_read(store.clone(), turn)?;
                let entries = read.execute()?;
                (read, entries, None)
            };
        read.check_owner(self)?;
        self.qualify_joined_terminal_read(&mut read, turn, terminal);
        let created_at_unix_seconds = current_unix_seconds().max(1);
        let entries = if self.persistence.transcript_uses_adapter() {
            let first_sequence = self.original_transcript_next_sequence(
                &store,
                &conversation_id,
                prepared_sequence,
            )?;
            let first_persistence = first_sequence == 1;
            let entries = self.runtime_transcript_entries_for_execution(
                &conversation_id,
                first_sequence,
                created_at_unix_seconds,
                turn,
                execution,
            )?;
            let mut entries =
                Self::new_runtime_transcript_entries(entries, &existing_entries, first_sequence)?;
            self.check_terminal_compaction_handoff_admission(
                turn,
                &existing_entries,
                &mut entries,
            )?;
            if entries.is_empty() {
                return Ok(0);
            }
            let path = store.transcript_path(&conversation_id)?;
            let batch =
                crate::storage::transcript::TranscriptAppendBatch::owned_rows(entries.clone())?;
            if (terminal && self.reuse_loop_owns_bookkeeping(turn))
                || RuntimeTranscriptProjection::live(self, &turn.turn_id)
                    .requires_terminal_append(&conversation_id, execution.final_turn || terminal)?
            {
                // The prepared read has already passed its original source
                // gate. Retain only its actual append proposal; no second
                // worker read or durability acknowledgment is manufactured.
                self.persistence
                    .queue_bookkeeping_candidate(RuntimeBookkeepingCandidate {
                        generation: 0,
                        checked_source: None,
                        turn: turn.clone(),
                        read: read.clone(),
                        persistence_key: persistence_key.clone(),
                        entries: entries.clone(),
                        append_proposal: Some(batch.clone()),
                        ordinary_mcp_append: false,
                        terminal_append_required: true,
                        detached_native_diagnostic: false,
                        awaiting_terminal_append: true,
                        directory: None,
                        blocked: false,
                        failure: None,
                        publication_failure: None,
                    });
            } else if read.joined_terminal
                && let Some(root) = read.budget_root()
            {
                // This ordinary append needs no replay-head fence. Keep its
                // descriptive charge until the exact writer ACK, using both the
                // saved read's writer qualification and the join's issued root.
                self.persistence.retain_completion_append(
                    Some(root.clone()),
                    None,
                    store.clone(),
                    path.clone(),
                    batch.clone(),
                );
            }
            self.persistence
                .queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                    path,
                    store,
                    batch,
                });
            if first_persistence {
                self.queue_saved_session_retention_operation(created_at_unix_seconds, false)?;
            }
            entries
        } else {
            let first_sequence =
                self.original_transcript_next_sequence(&store, &conversation_id, None)?;
            let entries = self.runtime_transcript_entries_for_execution(
                &conversation_id,
                first_sequence,
                created_at_unix_seconds,
                turn,
                execution,
            )?;
            let mut entries =
                Self::new_runtime_transcript_entries(entries, &existing_entries, first_sequence)?;
            self.check_terminal_compaction_handoff_admission(
                turn,
                &existing_entries,
                &mut entries,
            )?;
            if entries.is_empty() {
                return Ok(0);
            }
            self.append_transcript_with_admission_observation(&store, &entries, true)?;
            entries
        };
        self.agent
            .agent_persisted_execution_transcripts
            .insert(persistence_key);
        while self.agent.agent_persisted_execution_transcripts.len()
            > RUNTIME_PERSISTED_EXECUTION_TRANSCRIPT_LIMIT
        {
            let _ = self.agent.agent_persisted_execution_transcripts.pop_first();
        }
        self.agent_shell_store_mut()
            .record_transcript_append(&turn.pane_id, &entries)?;
        self.record_pane_transcript_ref(
            &turn.pane_id,
            format!("transcript:{}:{conversation_id}", turn.pane_id),
        )?;
        Ok(entries.len())
    }

    /// Keeps only transcript records that have not already been stored or
    /// queued for the same turn, then assigns one contiguous fresh sequence.
    ///
    /// A blocked turn can persist before approval and later acquire additional
    /// execution groups. Content identity makes that later persistence a delta
    /// while also making exact retries and process-restored writes idempotent.
    fn new_runtime_transcript_entries(
        entries: Vec<TranscriptEntry>,
        existing_entries: &[TranscriptEntry],
        first_sequence: u64,
    ) -> Result<Vec<TranscriptEntry>> {
        Self::new_completion_transcript_entries(
            entries,
            existing_entries,
            crate::runtime::persistence::RuntimeTranscriptNextSequence::Next(first_sequence),
        )
        .map(|(entries, _)| entries)
    }

    /// Persists the originating prompt and available settled observations when
    /// an active turn is interrupted before it can produce terminal execution.
    pub(crate) fn persist_interrupted_agent_turn_transcript(
        &mut self,
        turn: &AgentTurnRecord,
        reason: &str,
    ) -> Result<usize> {
        if self.completion_owns_transcript_policy(&turn.turn_id) {
            return Ok(0);
        }
        let Some((session_conversation_id, _)) = self
            .agent_shell_store()
            .get(&turn.pane_id)
            .map(|session| (session.session_id.clone(), session.ephemeral))
        else {
            return Ok(0);
        };
        if session_conversation_id != turn.conversation_id
            || self.agent_turn_transcript_is_ephemeral(turn)
        {
            return Ok(0);
        }
        let Some(store) = self.agent_turn_transcript_store(&turn.turn_id) else {
            return Ok(0);
        };
        let persistence_key = (
            turn.conversation_id.clone(),
            format!("interrupted:{}", turn.turn_id),
        );
        if self
            .agent
            .agent_persisted_execution_transcripts
            .contains(&persistence_key)
        {
            return Ok(0);
        }
        let imported = self.agent_turn_imported_history_sequence_high_water(&turn.turn_id);
        let prompt = self
            .agent_turn_contexts()
            .get(&turn.turn_id)
            .and_then(|context| {
                context.chronology().iter().rev().find_map(|event| {
                    let block = event.block();
                    (event.sequence().get() > imported
                        && block.source == ContextSourceKind::UserInstruction
                        && block.label == "user prompt"
                        && !block.content.trim().is_empty())
                    .then(|| (block.content.trim().to_string(), event.sequence()))
                })
            });
        // Receive turns can own execution evidence without a new user prompt.
        // An inherited prompt is not a source for a fresh interruption marker.
        let interruption = if let Some((prompt, prompt_sequence)) = prompt {
            let evidence: Vec<String> = self
                .agent_turn_executions()
                .get(&turn.turn_id)
                .map(|execution| {
                    execution
                        .action_results
                        .iter()
                        .map(|result| {
                            format!(
                                "action_id={} type={} status={}",
                                result.action_id,
                                result.action_type,
                                runtime_action_status_name(result.status),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let interrupted_block =
                mez_agent::transcript::interrupted_turn_context_block(&prompt, reason, &evidence);
            let context = self
                .agent_turn_contexts_mut()
                .get_mut(&turn.turn_id)
                .ok_or_else(|| MezError::invalid_state("interrupted turn context unavailable"))?;
            // A failed transcript publication may leave this exact context live.
            // Reuse its trailing marker instead of allocating a second occurrence.
            if !context.chronology().last().is_some_and(|event| {
                event.sequence() > prompt_sequence
                    && event.block() == &interrupted_block
                    && event.semantic_kind() == mez_agent::ContextSemanticKind::ReferenceEvent
            }) {
                context.append_reference_event(
                    interrupted_block.source,
                    interrupted_block.label,
                    interrupted_block.content,
                )?;
            }
            let marker = context
                .chronology()
                .last()
                .ok_or_else(|| MezError::invalid_state("interrupted turn marker unavailable"))?;
            Some((
                TranscriptContextEvent::InterruptedTurn {
                    event_sequence: Some(marker.sequence().get()),
                    prompt,
                    reason: reason.to_string(),
                    evidence,
                },
                marker.record(),
            ))
        } else {
            None
        };
        let created_at_unix_seconds = current_unix_seconds().max(1);
        let first_sequence = if self.persistence.transcript_uses_adapter() {
            // Candidate sequences are placeholders until checked actor acceptance.
            1
        } else {
            self.original_transcript_next_sequence(&store, &turn.conversation_id, None)?
        };
        let first_persistence = first_sequence == 1;
        let projection = RuntimeTranscriptProjection::live(self, &turn.turn_id);
        let mut entries = Vec::new();
        projection.insert_initial_user_transcript_event(
            &mut entries,
            &turn.conversation_id,
            first_sequence,
            created_at_unix_seconds,
            turn,
        )?;
        projection.insert_prompt_boundary_transcript_events(
            &mut entries,
            &turn.conversation_id,
            created_at_unix_seconds,
            turn,
        )?;
        projection.append_exact_execution_block_transcript_events(
            &mut entries,
            &turn.conversation_id,
            first_sequence,
            created_at_unix_seconds,
            turn,
        )?;
        projection.append_execution_state_controls(
            &mut entries,
            &turn.conversation_id,
            created_at_unix_seconds,
            turn,
        )?;
        if let Some((interrupted_event, interrupted_record)) = interruption {
            let interrupted_entry = TranscriptEntry {
                conversation_id: turn.conversation_id.clone(),
                sequence: first_sequence.saturating_add(entries.len() as u64),
                created_at_unix_seconds,
                role: TranscriptRole::System,
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                pane_id: turn.pane_id.clone(),
                content: mez_agent::transcript::TranscriptContextRecord::new(
                    interrupted_event,
                    interrupted_record,
                    projection
                        .context
                        .map(mez_agent::AgentContext::stable_block_records),
                )?
                .to_transcript_content()?,
            };
            interrupted_entry.validate()?;
            entries.push(interrupted_entry);
        }
        if entries.is_empty() {
            return Ok(0);
        }
        if self.persistence.transcript_uses_adapter() {
            self.persistence
                .queue_bookkeeping_candidate(RuntimeBookkeepingCandidate {
                    generation: 0,
                    checked_source: None,
                    turn: turn.clone(),
                    read: self.capture_bookkeeping_transcript_read(store.clone(), turn)?,
                    persistence_key,
                    entries,
                    append_proposal: None,
                    ordinary_mcp_append: false,
                    terminal_append_required: projection
                        .requires_terminal_append(&turn.conversation_id, true)?,
                    detached_native_diagnostic: false,
                    awaiting_terminal_append: false,
                    directory: None,
                    blocked: false,
                    failure: None,
                    publication_failure: None,
                });
            return Ok(0);
        }
        let read = self.capture_bookkeeping_transcript_read(store.clone(), turn)?;
        let existing_entries = read.execute()?;
        read.check_owner(self)?;
        entries = Self::new_runtime_transcript_entries(entries, &existing_entries, first_sequence)?;
        self.check_terminal_compaction_handoff_admission(turn, &existing_entries, &mut entries)?;
        if entries.is_empty() {
            return Ok(0);
        }
        if self.persistence.transcript_uses_adapter() {
            self.persistence
                .queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                    path: store.transcript_path(&turn.conversation_id)?,
                    store,
                    batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(
                        entries.clone(),
                    )?,
                });
            if first_persistence {
                self.queue_saved_session_retention_operation(created_at_unix_seconds, false)?;
            }
        } else {
            self.append_transcript_with_admission_observation(&store, &entries, false)?;
        }
        self.agent
            .agent_persisted_execution_transcripts
            .insert(persistence_key);
        while self.agent.agent_persisted_execution_transcripts.len()
            > RUNTIME_PERSISTED_EXECUTION_TRANSCRIPT_LIMIT
        {
            let _ = self.agent.agent_persisted_execution_transcripts.pop_first();
        }
        self.agent_shell_store_mut()
            .record_transcript_append(&turn.pane_id, &entries)?;
        self.record_pane_transcript_ref(
            &turn.pane_id,
            format!("transcript:{}:{}", turn.pane_id, turn.conversation_id),
        )?;
        Ok(entries.len())
    }

    /// Retains exact `apply_patch` payloads and observed outcomes for export.
    ///
    /// Durable transcript entries intentionally summarize patch actions so
    /// model context stays compact. This separate pane-session ledger preserves
    /// the exact patches for `/copy-patches` without feeding them back into later
    /// model prompts.
    fn record_runtime_agent_patch_results(
        &mut self,
        conversation_id: &str,
        execution: &AgentTurnExecution,
    ) {
        let Some(batch) = execution.response.action_batch.as_ref() else {
            return;
        };
        for action in &batch.actions {
            let AgentActionPayload::ApplyPatch { patch, strip } = &action.payload else {
                continue;
            };
            let Some(result) = execution
                .action_results
                .iter()
                .find(|candidate| candidate.action_id == action.id)
            else {
                continue;
            };
            if result.status == ActionStatus::Running {
                continue;
            }
            let record = RuntimeAgentPatchRecord {
                turn_id: execution.request.turn_id.clone(),
                action_id: action.id.clone(),
                status: runtime_action_status_name(result.status).to_string(),
                patch: patch.clone(),
                strip: *strip,
                error_code: result.error.as_ref().map(|error| error.code.clone()),
                error_message: Self::runtime_agent_patch_record_error_message(result),
            };
            let records = self
                .agent
                .agent_session_patch_records
                .entry(conversation_id.to_string())
                .or_default();
            // Running records are per-attempt placeholders. Settled records are
            // immutable so a later retry with the same action id stays visible.
            if let Some(existing) = records.iter_mut().rev().find(|candidate| {
                candidate.turn_id == record.turn_id
                    && candidate.action_id == record.action_id
                    && candidate.patch == record.patch
                    && candidate.status == "running"
            }) {
                *existing = record;
            } else if result.status == ActionStatus::Running
                || !records.iter().any(|candidate| candidate == &record)
            {
                records.push(record);
            }
        }
    }

    /// Retains patch action outcomes for the pane session that owns a turn.
    ///
    /// Recovery paths can remove an in-flight execution before transcript
    /// persistence runs, so action-result boundaries call this helper to keep
    /// `/copy-patches` complete for failed attempts as well as settled turns.
    pub(crate) fn record_runtime_agent_patch_results_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) {
        let Some(conversation_id) = self
            .agent_shell_store()
            .get(&turn.pane_id)
            .map(|session| session.session_id.clone())
        else {
            return;
        };
        self.record_runtime_agent_patch_results(&conversation_id, execution);
    }

    /// Returns the most useful retained diagnostic for one patch attempt.
    ///
    /// The action error often only says that the shell command exited nonzero.
    /// For `apply_patch` debugging, the captured patcher's stderr/stdout is the
    /// actionable text because it includes the failed hunk, affected path, and
    /// current-file context hints.
    fn runtime_agent_patch_record_error_message(result: &ActionResult) -> Option<String> {
        let generic = result.error.as_ref().map(|error| error.message.clone());
        if !result.is_error {
            return generic;
        }
        runtime_unrecovered_action_failure_output(result)
            .map(|output| output.trim().to_string())
            .filter(|output| !output.is_empty())
            .or(generic)
    }

    /// Builds durable transcript entries for one completed turn, including one
    /// initial environment entry that preserves the session directory.
    ///
    /// # Parameters
    /// - `conversation_id`: The durable transcript conversation id.
    /// - `first_sequence`: The next sequence number in the transcript.
    /// - `created_at_unix_seconds`: The timestamp assigned to appended entries.
    /// - `turn`: The turn whose execution is being persisted.
    /// - `execution`: The completed execution being converted into entries.
    fn runtime_transcript_entries_for_execution(
        &self,
        conversation_id: &str,
        first_sequence: u64,
        created_at_unix_seconds: u64,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<Vec<TranscriptEntry>> {
        let mut sequence = first_sequence;
        let mut entries = Vec::new();
        if sequence == 1
            && let Some(entry) = self.runtime_session_directory_transcript_entry(
                conversation_id,
                sequence,
                created_at_unix_seconds,
                turn,
            )
        {
            sequence = sequence.saturating_add(1);
            entries.push(entry);
        }
        let source = RuntimeTranscriptProjection::live(self, &turn.turn_id);
        entries.extend(source.entries_for_execution(
            conversation_id,
            sequence,
            created_at_unix_seconds,
            turn,
            execution,
        )?);
        Ok(entries)
    }

    /// Builds the one-time system transcript entry that makes saved sessions
    /// self-describing in `/resume` flows.
    ///
    /// Native directory references describe the agent workload workspace; pane
    /// process observations and frozen accounting origins remain independent.
    ///
    /// # Parameters
    /// - `conversation_id`: The durable transcript conversation id.
    /// - `sequence`: The sequence assigned to the context entry.
    /// - `created_at_unix_seconds`: The timestamp assigned to the context entry.
    /// - `turn`: The turn whose pane owns the saved session.
    fn runtime_session_directory_transcript_entry(
        &self,
        conversation_id: &str,
        sequence: u64,
        created_at_unix_seconds: u64,
        turn: &AgentTurnRecord,
    ) -> Option<TranscriptEntry> {
        let working_directory = self.agent_effective_working_directory(&turn.pane_id)?;
        let project_root = discover_project_root(&working_directory);
        let mut content = format!("cwd={}", working_directory.to_string_lossy());
        if !project_root.as_os_str().is_empty() {
            content.push('\n');
            content.push_str(&format!("project_root={}", project_root.to_string_lossy()));
        }
        Some(TranscriptEntry {
            conversation_id: conversation_id.to_string(),
            sequence,
            created_at_unix_seconds,
            role: TranscriptRole::System,
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            content,
        })
    }

    /// Retains the latest model-authored `say` text for pane-local copy commands.
    pub(crate) fn record_agent_copy_output(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) {
        let Some(batch) = execution.response.action_batch.as_ref() else {
            return;
        };
        let Some((output, content_type)) = batch.actions.iter().rev().find_map(|action| {
            if let AgentActionPayload::Say {
                text, content_type, ..
            } = &action.payload
                && !text.trim().is_empty()
            {
                Some((text.clone(), content_type.clone()))
            } else {
                None
            }
        }) else {
            return;
        };
        self.agent.agent_copy_outputs.insert(
            turn.pane_id.clone(),
            RuntimeAgentCopyOutput {
                turn_id: turn.turn_id.clone(),
                output,
                content_type,
            },
        );
    }

    /// Adds provider-reported token usage to the active pane conversation.
    #[cfg(test)]
    pub(crate) fn record_agent_provider_token_usage(
        &mut self,
        pane_id: &str,
        usage: ModelTokenUsage,
    ) {
        let agent_id = format!("agent-{pane_id}");
        let profile = self
            .active_model_profile_for_pane(pane_id, &agent_id, None)
            .ok()
            .map(|(_, profile)| profile);
        self.record_agent_provider_token_usage_with_profile(
            pane_id,
            usage,
            usage,
            profile.as_ref(),
        );
    }

    /// Adds provider-reported token usage using the exact selected model profile.
    pub(crate) fn record_agent_provider_token_usage_with_profile(
        &mut self,
        pane_id: &str,
        usage: ModelTokenUsage,
        latest_context_usage: ModelTokenUsage,
        profile: Option<&ModelProfile>,
    ) {
        if usage.is_zero() {
            return;
        }
        let conversation_id = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
            .unwrap_or_else(|| format!("pane:{pane_id}"));
        let token_usage_key = profile
            .map(|profile| ModelTokenUsageKey::new(profile.provider.clone(), profile.model.clone()))
            .unwrap_or_else(ModelTokenUsageKey::unknown);
        self.record_native_usage_observation(
            &conversation_id,
            Some(pane_id),
            &crate::storage::token_usage::AccountingOrigin::Unattributed,
            &token_usage_key,
            usage,
            new_token_usage_event_id(),
        );
        self.record_agent_latest_context_usage(&conversation_id, latest_context_usage, profile);
    }

    /// Updates only the accepted ordinary request sample, never cumulative expense.
    pub(super) fn record_agent_latest_context_usage(
        &mut self,
        conversation_id: &str,
        latest_context_usage: ModelTokenUsage,
        profile: Option<&ModelProfile>,
    ) {
        let conversation_id = conversation_id.to_string();
        if let Some(profile) = profile {
            let profile_key = ModelTokenUsageKey::new(&profile.provider, &profile.model);
            let context_usage = if latest_context_usage.input_tokens > 0 {
                self.agent
                    .agent_latest_request_usage_by_conversation
                    .insert(
                        conversation_id.clone(),
                        mez_agent::LatestModelRequestUsage {
                            model: profile_key.clone(),
                            usage: latest_context_usage,
                        },
                    );
                Some(latest_context_usage)
            } else {
                self.agent
                    .agent_latest_request_usage_by_conversation
                    .get(&conversation_id)
                    .filter(|sample| sample.model == profile_key)
                    .map(|sample| sample.usage)
            };
            if let Some(snapshot) = context_usage
                .and_then(|usage| mez_agent::agent_context_usage_snapshot(profile, usage))
            {
                if let Some(display) = runtime_agent_provider_context_usage_display(snapshot) {
                    self.agent
                        .agent_context_usage_by_conversation
                        .insert(conversation_id.clone(), display);
                }
                self.agent
                    .agent_context_usage_snapshot_by_conversation
                    .insert(conversation_id, snapshot);
            } else {
                if context_usage.is_none() {
                    self.agent
                        .agent_latest_request_usage_by_conversation
                        .remove(&conversation_id);
                }
                self.agent
                    .agent_context_usage_by_conversation
                    .remove(&conversation_id);
                self.agent
                    .agent_context_usage_snapshot_by_conversation
                    .remove(&conversation_id);
            }
        }
        let _ = self.checkpoint_agent_session_metadata();
    }

    /// Stores auxiliary provider token usage for the active pane conversation.
    ///
    /// Router/auto-sizing requests happen before the main assistant response and
    /// therefore do not have a user-visible model profile for context-window
    /// display. They should still appear in provider/model token accounting so
    /// `/status` and durable metadata include their cost.
    pub(crate) fn record_agent_provider_token_usage_by_model(
        &mut self,
        pane_id: &str,
        usage_by_model: &BTreeMap<ModelTokenUsageKey, ModelTokenUsage>,
    ) {
        let conversation_id = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
            .unwrap_or_else(|| format!("pane:{pane_id}"));
        self.record_agent_provider_token_usage_for_conversation(
            pane_id,
            &conversation_id,
            usage_by_model,
        );
    }

    /// Stores provider token usage against its originating conversation.
    pub(crate) fn record_agent_provider_token_usage_for_conversation(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        usage_by_model: &BTreeMap<ModelTokenUsageKey, ModelTokenUsage>,
    ) {
        if usage_by_model.is_empty() {
            return;
        }
        for (key, usage) in usage_by_model {
            self.record_native_usage_observation(
                conversation_id,
                Some(pane_id),
                &crate::storage::token_usage::AccountingOrigin::Unattributed,
                key,
                *usage,
                new_token_usage_event_id(),
            );
        }
    }

    /// Charges one accepted output-cutoff attempt without replacing the latest
    /// successful ordinary-execution input sample used for context display.
    pub(crate) fn record_agent_output_cutoff_usage(
        &mut self,
        turn: &AgentTurnRecord,
        error: &MezError,
    ) {
        let Some(_state) = error.provider_output_limit_state() else {
            return;
        };
        let Some(profile) = self.agent_turn_model_profile(&turn.turn_id) else {
            return;
        };
        let key = ModelTokenUsageKey::new(&profile.provider, &profile.model);
        let usage = error.provider_incurred_usage();
        if usage.is_zero() {
            return;
        }
        self.integration
            .runtime_metrics_mut()
            .record_provider_cumulative_token_usage(usage, &key);
        self.record_agent_provider_token_usage_for_conversation(
            &turn.pane_id,
            &turn.conversation_id,
            &BTreeMap::from([(key, usage)]),
        );
    }

    /// Settles exact issued title expense without touching latest request samples.
    /// Conversation/session totals survive cancellation; pane totals require the
    /// original conversation and root incarnation. Storage uses the attempt ID.
    pub(super) fn record_session_title_usage(
        &mut self,
        task: &super::RuntimeAgentSessionTitleTask,
        usage: ModelTokenUsage,
    ) {
        if usage.is_zero() {
            return;
        }
        let key = ModelTokenUsageKey::new(&task.model_profile.provider, &task.model_profile.model);
        self.integration
            .runtime_metrics_mut()
            .record_provider_cumulative_token_usage(usage, &key);
        let same_pane = self
            .agent_shell_store()
            .get(&task.pane_id)
            .is_some_and(|session| session.session_id == task.conversation_id)
            && task.pane_process.as_ref().is_some_and(|identity| {
                self.pane_process_identity(&task.pane_id)
                    .ok()
                    .is_some_and(|current| identity.same_incarnation(&current))
            });
        self.record_native_usage_observation(
            &task.conversation_id,
            same_pane.then_some(task.pane_id.as_str()),
            &task.accounting_origin,
            &key,
            usage,
            format!("title:{}", task.attempt_id),
        );
    }

    /// Stores the latest provider-reported quota usage for the active pane conversation.
    pub(crate) fn record_agent_provider_quota_usage(
        &mut self,
        pane_id: &str,
        quota_usage: &[ProviderQuotaUsage],
    ) {
        let conversation_id = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
            .unwrap_or_else(|| format!("pane:{pane_id}"));
        self.record_agent_provider_quota_usage_for_conversation(
            pane_id,
            &conversation_id,
            quota_usage,
        );
    }

    /// Stores provider quota usage against its originating conversation.
    pub(crate) fn record_agent_provider_quota_usage_for_conversation(
        &mut self,
        _pane_id: &str,
        conversation_id: &str,
        quota_usage: &[ProviderQuotaUsage],
    ) {
        if quota_usage.is_empty() {
            return;
        }
        self.agent
            .agent_quota_usage_by_conversation
            .insert(conversation_id.to_string(), quota_usage.to_vec());
        let _ = self.checkpoint_agent_session_metadata();
    }
}
