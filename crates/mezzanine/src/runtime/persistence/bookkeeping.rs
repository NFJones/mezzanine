//! Ordered candidate ownership before checked transcript append admission.
//!
//! Candidates survive terminal cleanup but are not receipts or logical rows.
//! Only one candidate per conversation may be checked at a time; a failed read
//! retains its candidate and fences subsequent history admission fail-closed.

use super::{AgentTranscriptStore, RuntimePersistenceComponent};
use crate::error::{MezError, Result};
use crate::runtime::RuntimeBookkeepingCandidate;
use crate::runtime::agent::RuntimeCompletionCheckedSource;
use crate::storage::transcript::TranscriptAppendBatch;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Prior candidates for one conversation. Required candidates also serialize
/// with one another across stores; diagnostics serialize by destination.
#[derive(Default)]
struct BookkeepingOrder {
    required: bool,
    targets: BTreeSet<Option<PathBuf>>,
}

impl BookkeepingOrder {
    fn record(&mut self, candidate: &RuntimeBookkeepingCandidate) -> bool {
        let required = !candidate.is_detached_archive_diagnostic();
        let target = candidate.bookkeeping_target();
        let earlier = (required && self.required)
            || self.targets.contains(&None)
            || (target.is_none() && !self.targets.is_empty());
        self.required |= required;
        !self.targets.insert(target) || earlier
    }
}

/// Only the new append's exact batch and bounded provenance survive the
/// checked read. This receipt neither selects a worker nor fences history.
pub(super) struct CompletionAppend {
    root: Option<(String, String)>,
    source: Option<RuntimeCompletionCheckedSource>,
    store: AgentTranscriptStore,
    path: PathBuf,
    batch: TranscriptAppendBatch,
}

impl std::fmt::Debug for CompletionAppend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CompletionAppend")
    }
}

/// Private active-read identity, not candidate evidence or execution authority.
/// Strong old work references prevent allocation ABA after claim retirement.
#[derive(Clone)]
pub(crate) struct RuntimeBookkeepingClaimIdentity(Arc<()>);

impl PartialEq for RuntimeBookkeepingClaimIdentity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for RuntimeBookkeepingClaimIdentity {}
impl std::fmt::Debug for RuntimeBookkeepingClaimIdentity {
    /// Do not publish pointer values as a reconstitutable identifier.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RuntimeBookkeepingClaimIdentity")
    }
}

/// Producer-created proof of ownership of one exact immutable candidate.
/// It is neither checked archive acceptance, disk durability nor gate success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeCompletionCandidateWitness {
    generation: u64,
    snapshot_id: String,
    persistence_key: (String, String),
    /// Shared actual candidate boundary; labels alone cannot grant acceptance.
    checked_source: RuntimeCompletionCheckedSource,
}

impl RuntimeCompletionCandidateWitness {
    /// Returns the generation actually owned by the existing candidate queue.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    /// Returns this exact candidate's checked-admission receipt, not durability.
    pub(crate) fn checked_source(&self) -> &RuntimeCompletionCheckedSource {
        &self.checked_source
    }
    /// Returns the exact canonical evidence digest, not merely a turn identity.
    pub(crate) fn snapshot_id(&self) -> &str {
        &self.snapshot_id
    }
}

/// Actual producer acceptance; changed evidence never reuses an earlier witness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimeCompletionCandidateAcceptance {
    Accepted(RuntimeCompletionCandidateWitness),
    AlreadyAccepted(RuntimeCompletionCandidateWitness),
}

impl RuntimeCompletionCandidateAcceptance {
    /// Extracts the same opaque witness from new or identical existing ownership.
    pub(crate) fn witness(&self) -> &RuntimeCompletionCandidateWitness {
        match self {
            Self::Accepted(witness) | Self::AlreadyAccepted(witness) => witness,
        }
    }
}

impl RuntimePersistenceComponent {
    /// Injects generation exhaustion only in isolated ownership tests.
    #[cfg(test)]
    pub(crate) fn set_bookkeeping_generation_for_tests(&mut self, generation: u64) {
        self.next_bookkeeping_generation = generation;
    }

    /// Retains a completion snapshot in the EXISTING candidate owner. The caller
    /// must cache the returned witness before any fallible/async boundary. No
    /// legacy void/zero result is interpreted as acceptance. Required validation,
    /// collision or exhaustion failure occurs before queue mutation.
    pub(crate) fn retain_completion_bookkeeping_candidate(
        &mut self,
        mut candidate: RuntimeBookkeepingCandidate,
    ) -> Result<RuntimeCompletionCandidateAcceptance> {
        candidate.read = candidate.read.freeze_completion();
        let bytes = candidate.completion_snapshot_bytes()?;
        let snapshot_id: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        for existing in self
            .bookkeeping_candidates
            .iter()
            .filter(|existing| existing.persistence_key == candidate.persistence_key)
        {
            let existing_bytes = existing.completion_snapshot_bytes()?;
            let existing_id: String = Sha256::digest(&existing_bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            if existing_id != snapshot_id {
                continue;
            }
            if existing_bytes != bytes {
                return Err(MezError::invalid_state(
                    "completion snapshot identity collision",
                ));
            }
            return Ok(RuntimeCompletionCandidateAcceptance::AlreadyAccepted(
                RuntimeCompletionCandidateWitness {
                    generation: existing.generation,
                    snapshot_id,
                    persistence_key: existing.persistence_key.clone(),
                    checked_source: existing.checked_source.clone().ok_or_else(|| {
                        MezError::invalid_state(
                            "completion candidate lacks exact checked-source owner",
                        )
                    })?,
                },
            ));
        }
        let generation = self
            .next_bookkeeping_generation
            .checked_add(1)
            .ok_or_else(|| {
                MezError::invalid_state("completion bookkeeping generation exhausted")
            })?;
        if self.bookkeeping_claims.contains_key(&generation)
            || self
                .bookkeeping_candidates
                .iter()
                .any(|entry| entry.generation == generation)
        {
            return Err(MezError::invalid_state(
                "completion bookkeeping generation is already owned",
            ));
        }
        candidate.generation = generation;
        let checked_source = RuntimeCompletionCheckedSource::pending();
        candidate.checked_source = Some(checked_source.clone());
        let witness = RuntimeCompletionCandidateWitness {
            generation,
            snapshot_id,
            persistence_key: candidate.persistence_key.clone(),
            checked_source,
        };
        self.invalidate_prompt_history_for_bookkeeping(&candidate);
        self.bookkeeping_candidates.push(candidate);
        self.next_bookkeeping_generation = generation;
        Ok(RuntimeCompletionCandidateAcceptance::Accepted(witness))
    }

    /// Retains chronology before its live turn state is removed.
    pub(crate) fn queue_bookkeeping_candidate(
        &mut self,
        mut candidate: RuntimeBookkeepingCandidate,
    ) {
        self.next_bookkeeping_generation = self.next_bookkeeping_generation.saturating_add(1);
        candidate.generation = self.next_bookkeeping_generation;
        // Legacy retention cannot import another generation's checked receipt.
        candidate.checked_source = None;
        self.invalidate_prompt_history_for_bookkeeping(&candidate);
        self.bookkeeping_candidates.push(candidate);
    }

    /// Orders new unchecked authority against a prompt's worker commit, even
    /// when accepting the candidate has not allocated any transcript rows yet.
    fn invalidate_prompt_history_for_bookkeeping(
        &mut self,
        candidate: &RuntimeBookkeepingCandidate,
    ) {
        let conversation = &candidate.turn.conversation_id;
        let Some(store) = self.transcript_store() else {
            return;
        };
        if candidate.fences_history_at(conversation, Some(store))
            && let Ok(path) = store.transcript_path(conversation)
        {
            self.invalidate_prompt_history_at_path(&path, conversation);
        }
    }

    /// Claims the oldest unblocked candidate for each ordering domain.
    pub(crate) fn claim_bookkeeping_candidates(
        &mut self,
        canonical_writers: &std::collections::BTreeSet<String>,
    ) -> Vec<RuntimeBookkeepingCandidate> {
        let mut seen = BTreeMap::<&str, BookkeepingOrder>::new();
        self.bookkeeping_candidates
            .iter()
            .filter_map(|candidate| {
                if candidate.awaiting_terminal_append {
                    return None;
                }
                if canonical_writers.contains(&candidate.turn.conversation_id)
                    || seen
                        .entry(&candidate.turn.conversation_id)
                        .or_default()
                        .record(candidate)
                    || candidate.blocked
                    || self.bookkeeping_claims.contains_key(&candidate.generation)
                {
                    return None;
                }
                self.bookkeeping_claims.insert(
                    candidate.generation,
                    RuntimeBookkeepingClaimIdentity(Arc::new(())),
                );
                Some(candidate.clone())
            })
            .collect()
    }

    /// Borrows the original candidate's routing key without claiming its read.
    pub(crate) fn bookkeeping_candidate_conversation(&self, generation: u64) -> Option<&str> {
        self.bookkeeping_candidates
            .iter()
            .find(|candidate| candidate.generation == generation)
            .map(|candidate| candidate.turn.conversation_id.as_str())
    }

    /// Claims only the requested oldest conversation candidate for synchronous
    /// completion. It never steals another conversation's pending read claim.
    pub(crate) fn claim_bookkeeping_candidate_generation(
        &mut self,
        generation: u64,
    ) -> Option<RuntimeBookkeepingCandidate> {
        let candidate = self
            .bookkeeping_candidates
            .iter()
            .find(|candidate| candidate.generation == generation)?;
        if candidate.blocked
            || candidate.awaiting_terminal_append
            || self.bookkeeping_claims.contains_key(&generation)
            || self
                .bookkeeping_candidates
                .iter()
                .find(|other| {
                    candidate.shares_bookkeeping_order(other) && !other.awaiting_terminal_append
                })
                .is_none_or(|candidate| candidate.generation != generation)
            || self.bookkeeping_candidates.iter().any(|other| {
                candidate.shares_bookkeeping_order(other)
                    && self.bookkeeping_claims.contains_key(&other.generation)
            })
        {
            return None;
        }
        let candidate = candidate.clone();
        self.bookkeeping_claims
            .insert(generation, RuntimeBookkeepingClaimIdentity(Arc::new(())));
        Some(candidate)
    }

    /// Qualified candidates remain here through the exact terminal append ACK.
    /// This is positive component evidence, not a complete drain inventory.
    pub(crate) fn required_terminal_archive_pending(&self, root: &(String, String)) -> bool {
        self.required_terminal_archive_roots()
            .any(|owner| owner == root)
    }

    #[cfg(test)]
    pub(crate) fn budget_completion_append_pending_for_tests(
        &self,
        root: &(String, String),
        path: &Path,
        batch: &TranscriptAppendBatch,
    ) -> bool {
        self.completion_appends.iter().any(|receipt| {
            receipt.root.as_ref() == Some(root) && receipt.path == path && &receipt.batch == batch
        })
    }

    /// Ordinary joined-child receipts have no checked-source witness. Their
    /// actor ingress must still validate the tagged writer's current claim.
    pub(crate) fn joined_archive_requires_transcript_claim(
        &self,
        path: &Path,
        batch: &TranscriptAppendBatch,
    ) -> bool {
        self.completion_appends.iter().any(|receipt| {
            receipt.source.is_none() && receipt.path == path && &receipt.batch == batch
        })
    }

    /// A checked ordinary completion requires a physical attempt even before
    /// the first writer is issued. Compare values only to refuse compatibility
    /// callbacks; no value match is sufficient to adopt a physical result.
    pub(crate) fn checked_archive_requires_transcript_attempt(
        &self,
        path: &Path,
        batch: &TranscriptAppendBatch,
    ) -> bool {
        self.completion_appends.iter().any(|receipt| {
            receipt.source.is_some() && receipt.path == path && &receipt.batch == batch
        })
    }

    /// Looks up a live append only after actor authentication. A checked
    /// candidate can own the proposal directly or through the ordinary receipt.
    pub(in crate::runtime) fn checked_source_for_transcript_append(
        &self,
        store: &AgentTranscriptStore,
        path: &Path,
        batch: &TranscriptAppendBatch,
    ) -> Option<RuntimeCompletionCheckedSource> {
        let mut sources = self
            .completion_appends
            .iter()
            .filter(|receipt| {
                receipt.path == path
                    && receipt.store.shares_handle_identity(store)
                    && receipt.batch.shares_ordinary_proposal(batch)
            })
            .filter_map(|receipt| receipt.source.as_ref())
            .chain(self.bookkeeping_candidates.iter().filter_map(|candidate| {
                let (owner, proposal) = candidate.terminal_append_proposal()?;
                (owner.shares_handle_identity(store)
                    && proposal.shares_ordinary_proposal(batch)
                    && owner
                        .transcript_path(batch.conversation_id())
                        .is_ok_and(|owned| owned == path))
                .then_some(candidate.checked_source.as_ref())
                .flatten()
            }));
        let source = sources.next()?;
        sources.all(|other| other == source).then(|| source.clone())
    }

    /// Iterates original attribution across checked reads and actual appends.
    pub(crate) fn required_terminal_archive_roots(
        &self,
    ) -> impl Iterator<Item = &(String, String)> {
        self.bookkeeping_candidates
            .iter()
            .filter_map(RuntimeBookkeepingCandidate::required_terminal_archive_root)
            .chain(
                self.completion_appends
                    .iter()
                    .filter_map(|receipt| receipt.root.as_ref()),
            )
    }

    /// Called after the exact checked append has an accepted queue owner.
    pub(crate) fn retain_completion_append(
        &mut self,
        root: Option<(String, String)>,
        source: Option<RuntimeCompletionCheckedSource>,
        store: AgentTranscriptStore,
        path: PathBuf,
        batch: TranscriptAppendBatch,
    ) {
        self.completion_appends.push(CompletionAppend {
            root,
            source,
            store,
            path,
            batch,
        });
    }

    /// Reports whether unchecked history or an unsettled terminal append
    /// fences this conversation. Ordinary pending raw rows remain available
    /// for checked logical replay; a checked typed terminal candidate stays
    /// owned here until its actual ordinary source append completes.
    pub(crate) fn bookkeeping_pending(&self, conversation_id: &str) -> bool {
        self.bookkeeping_pending_at(conversation_id, self.transcript_store())
    }

    /// A live turn can have a frozen store distinct from the installed store.
    pub(crate) fn bookkeeping_pending_at(
        &self,
        conversation_id: &str,
        store: Option<&crate::storage::transcript::AgentTranscriptStore>,
    ) -> bool {
        self.reuse_history_quarantine
            .contains_key(&conversation_id.to_ascii_lowercase())
            || self.initial_transcript_pending(conversation_id)
            || self
                .bookkeeping_candidates
                .iter()
                .any(|candidate| candidate.fences_history_at(conversation_id, store))
            // Initial publications already fence above, including empty batches.
            || self
                .pending_ordinary_transcript_rows(conversation_id)
                .any(|entry| {
                    entry.role == mez_agent::transcript::TranscriptRole::System
                        && entry
                            .content
                            .starts_with(crate::storage::transcript::compaction_handoff::MARKER)
                })
    }

    /// A failed archive check remains fenced but must not look like a healthy
    /// pending wait to a retained loop continuation. This never retries its read.
    pub(crate) fn bookkeeping_failure(&self, conversation: &str) -> Option<MezError> {
        if let Some(error) = self
            .reuse_history_quarantine
            .get(&conversation.to_ascii_lowercase())
        {
            return Some(error.clone());
        }
        self.bookkeeping_candidates
            .iter()
            .filter(|candidate| candidate.fences_history_at(conversation, self.transcript_store()))
            .find_map(|candidate| candidate.failure.as_deref().cloned())
    }

    /// Lists folded conversation names that must not enter history recovery.
    pub(crate) fn reuse_quarantined_conversations(&self) -> impl Iterator<Item = &String> {
        self.reuse_history_quarantine.keys()
    }

    /// Shares only deny information with a receipt worker, never admission authority.
    pub(crate) fn reuse_receipt_fences(
        &self,
    ) -> std::sync::Arc<std::sync::RwLock<BTreeSet<String>>> {
        self.reuse_receipt_fences.clone()
    }

    /// Installs a deny-only fence for the original conversation, with no worker offer.
    pub(crate) fn quarantine_reuse_history(&mut self, conversation: &str, error: MezError) {
        self.reuse_receipt_fences
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(conversation.to_ascii_lowercase());
        if let Some(path) = self
            .transcript_store()
            .and_then(|store| store.transcript_path(conversation).ok())
        {
            self.invalidate_prompt_history_at_path(&path, conversation);
        }
        self.reuse_history_quarantine
            .entry(conversation.to_ascii_lowercase())
            .or_insert(error);
    }

    /// Consumes an exact worker claim; duplicate results cannot admit another append.
    pub(crate) fn take_bookkeeping_candidate(
        &mut self,
        generation: u64,
    ) -> Option<RuntimeBookkeepingCandidate> {
        self.bookkeeping_claims.remove(&generation)?;
        let index = self
            .bookkeeping_candidates
            .iter()
            .position(|candidate| candidate.generation == generation)?;
        Some(self.bookkeeping_candidates.remove(index))
    }

    /// Captures the current claim, never restores a handle received from work.
    pub(crate) fn bookkeeping_claim_identity(
        &self,
        generation: u64,
    ) -> Option<RuntimeBookkeepingClaimIdentity> {
        self.bookkeeping_claims.get(&generation).cloned()
    }

    /// Peeks without consuming the exact owner; stale numeric aliases cannot
    /// consume a later legacy candidate even if its saturated generation repeats.
    pub(crate) fn bookkeeping_candidate_for_claim(
        &self,
        generation: u64,
        identity: &RuntimeBookkeepingClaimIdentity,
    ) -> Option<&RuntimeBookkeepingCandidate> {
        if self.bookkeeping_claims.get(&generation) != Some(identity) {
            return None;
        }
        self.bookkeeping_candidates
            .iter()
            .find(|candidate| candidate.generation == generation)
    }

    /// Consumes only the same live claim verified before actor admission.
    pub(crate) fn take_bookkeeping_candidate_for_claim(
        &mut self,
        generation: u64,
        identity: &RuntimeBookkeepingClaimIdentity,
    ) -> Option<RuntimeBookkeepingCandidate> {
        self.bookkeeping_candidate_for_claim(generation, identity)?;
        self.take_bookkeeping_candidate(generation)
    }

    /// Retains a failed candidate without automatically replaying an uncertain append.
    pub(crate) fn block_bookkeeping_candidate(
        &mut self,
        mut candidate: RuntimeBookkeepingCandidate,
    ) {
        self.bookkeeping_candidates.retain(|existing| {
            !(existing.awaiting_terminal_append
                && existing.generation == candidate.generation
                && existing.persistence_key == candidate.persistence_key
                && existing.terminal_append_proposal() == candidate.terminal_append_proposal())
        });
        candidate.blocked = true;
        candidate.awaiting_terminal_append = false;
        self.bookkeeping_candidates.insert(0, candidate);
    }

    /// Retains the original checked candidate in its existing owner while its
    /// already queued append runs. It cannot be claimed for another read.
    pub(crate) fn retain_terminal_bookkeeping_candidate(
        &mut self,
        candidate: RuntimeBookkeepingCandidate,
    ) {
        self.bookkeeping_candidates.push(candidate);
    }

    /// Only the retained reuse terminal proposal can authorize a receipt check.
    pub(crate) fn is_reuse_archive_append(
        &self,
        store: &AgentTranscriptStore,
        path: &Path,
        batch: &TranscriptAppendBatch,
    ) -> bool {
        self.bookkeeping_candidates.iter().any(|candidate| {
            candidate.read.reuse_terminal
                && candidate
                    .terminal_append_proposal()
                    .is_some_and(|(owner, proposal)| {
                        owner.shares_handle_identity(store)
                            && proposal.shares_ordinary_proposal(batch)
                            && owner
                                .transcript_path(batch.conversation_id())
                                .is_ok_and(|owned| owned == path)
                    })
        })
    }

    pub(crate) fn is_ordinary_mcp_archive_append(
        &self,
        path: &Path,
        batch: &TranscriptAppendBatch,
    ) -> bool {
        self.bookkeeping_candidates.iter().any(|candidate| {
            candidate.ordinary_mcp_append
                && candidate
                    .terminal_append_proposal()
                    .is_some_and(|(store, proposal)| {
                        proposal == batch
                            && store
                                .transcript_path(batch.conversation_id())
                                .is_ok_and(|owned| owned == path)
                    })
        })
    }

    /// Records a qualified admission refusal against the still-unsettled
    /// checked MCP proposal without changing its read or append evidence.
    pub(crate) fn retain_ordinary_mcp_receipt_refusal(
        &mut self,
        store: &AgentTranscriptStore,
        path: &Path,
        batch: &TranscriptAppendBatch,
        error: &MezError,
    ) -> bool {
        let Some(source) = self.checked_source_for_transcript_append(store, path, batch) else {
            return false;
        };
        if !source.accepted() || source.append_settled() {
            return false;
        }
        let mut owners = self.bookkeeping_candidates.iter_mut().filter(|candidate| {
            candidate.ordinary_mcp_append
                && candidate.checked_source.as_ref() == Some(&source)
                && candidate
                    .terminal_append_proposal()
                    .is_some_and(|(owner, proposal)| {
                        owner.shares_handle_identity(store)
                            && proposal.shares_ordinary_proposal(batch)
                            && owner
                                .transcript_path(batch.conversation_id())
                                .is_ok_and(|owned| owned == path)
                    })
        });
        let Some(owner) = owners.next() else {
            return false;
        };
        if owners.next().is_some() {
            return false;
        }
        // The checked read succeeded. Keep that evidence and the append fence,
        // but expose the first actual persistence refusal to its consumer.
        owner.failure.get_or_insert_with(|| Box::new(error.clone()));
        true
    }

    /// Retains a terminal append's nonretryable failure in its existing exact
    /// candidate owner. Partial effects stay fenced; this never reissues a write.
    pub(crate) fn fail_terminal_bookkeeping_append(
        &mut self,
        path: &std::path::Path,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        issued_store: Option<&AgentTranscriptStore>,
        error: &str,
    ) {
        let mut quarantine = false;
        for candidate in &mut self.bookkeeping_candidates {
            let checked = candidate.checked_source.is_some();
            if candidate
                .terminal_append_proposal()
                .is_some_and(|(store, proposal)| {
                    store
                        .transcript_path(batch.conversation_id())
                        .is_ok_and(|owned| owned == path)
                        && match issued_store {
                            Some(issued) => {
                                store.shares_handle_identity(issued)
                                    && proposal.shares_ordinary_proposal(batch)
                            }
                            None => !checked && proposal == batch,
                        }
                })
            {
                quarantine |= candidate.read.reuse_terminal && issued_store.is_some();
                candidate.failure.get_or_insert_with(|| {
                    Box::new(MezError::invalid_state(format!(
                        "terminal transcript append failed: {error}"
                    )))
                });
            }
        }
        if quarantine {
            self.quarantine_reuse_history(
                batch.conversation_id(),
                MezError::invalid_state(format!(
                    "original reuse archive settlement failed: {error}; start a fresh conversation"
                )),
            );
        }
    }

    /// Retires only an exact successful write after ordinary receipt validation.
    pub(super) fn settle_terminal_bookkeeping_append(
        &mut self,
        path: &Path,
        batch: &TranscriptAppendBatch,
        store: &AgentTranscriptStore,
    ) {
        self.completion_appends.retain(|receipt| {
            if receipt.path == path
                && receipt.store.shares_handle_identity(store)
                && receipt.batch.shares_ordinary_proposal(batch)
            {
                if let Some(source) = &receipt.source {
                    source.observe_append_settlement();
                }
                false
            } else {
                true
            }
        });
        self.bookkeeping_candidates.retain(|candidate| {
            let settled = candidate
                .terminal_append_proposal()
                .is_some_and(|(owner, proposal)| {
                    proposal.shares_ordinary_proposal(batch)
                        && owner.shares_handle_identity(store)
                        && owner
                            .transcript_path(batch.conversation_id())
                            .is_ok_and(|owned| owned == path)
                });
            if settled && let Some(source) = &candidate.checked_source {
                source.observe_append_settlement();
            }
            !settled
        });
    }

    /// Explicit queued rollback may abandon its receipt fence, but an actual
    /// in-flight proposal keeps the original candidate until settlement.
    pub(super) fn cancel_unissued_terminal_bookkeeping(&mut self, cid: &str) {
        // The caller has already discarded explicitly rolled-back queued work.
        // Issued appends, including refused writes, remain in the in-flight owner.
        let mut receipts = std::mem::take(&mut self.completion_appends);
        receipts.retain(|receipt| {
            receipt.batch.conversation_id() != cid
                || self.pending_checked_transcript_matches(
                    &receipt.store,
                    &receipt.path,
                    &receipt.batch,
                )
        });
        self.completion_appends = receipts;
        let removable = self
            .bookkeeping_candidates
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| {
                let (store, batch) = candidate.terminal_append_proposal()?;
                (batch.conversation_id() == cid
                    && store.transcript_path(cid).is_ok_and(|path| {
                        !self.pending_checked_transcript_matches(store, &path, batch)
                    }))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        // These positions belong to this unchanged actor-owned vector; a
        // saturated generation label cannot select an unrelated candidate.
        for index in removable.into_iter().rev() {
            self.bookkeeping_candidates.remove(index);
        }
    }
}
