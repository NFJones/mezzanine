//! Actor-owned transfer and bounded retirement of completed action outcomes.
//!
//! A receipt is reserved only for an admitted current execution/action/attempt.
//! The original outcome moves here before delivery authority is retired. Raw
//! payload is released only after canonical execution owns its terminal result;
//! subsequent phase records carry identity and diagnostics, not another result
//! chronology. Receipt custody never retries hooks/audit, grants policy
//! authority or invents native evidence. Publication recovery may transfer an
//! unfinished admitted sibling to the existing dispatcher after its predecessor
//! prefix installs; whole-group acknowledgement still gates ordinary provider
//! handoff. Exact joined-mail coordination retains a distinct pending source.
//!
//! External and native ingress share the original group retirement owner.
//! Publication-only recovery never re-enters outcome projection or required
//! gates; native nonterminal handoff stays with its exact next-phase owner.

use super::token_budget::activity::RootKey;
use super::*;
use std::fmt;

mod evidence;
mod messages;
mod original;
mod replay;
pub(crate) use messages::RuntimeMessageActionAdmission;
pub(crate) use messages::RuntimeMessageActionSource;
mod retirement;
use retirement::CompletionGroup;
pub(in crate::runtime) use retirement::CompletionScope;
mod provider_handoff;
pub(super) use provider_handoff::CompletionProviderHandoff;
use provider_handoff::ProviderHandoffOwner;
mod filesystem;
pub(crate) use filesystem::{
    NativeFilesystemArchiveAcceptance, NativeFilesystemArchiveObservation,
    NativeFilesystemArchiveSettlement, NativeFilesystemRefusalTransfer, NativeFilesystemTransfer,
};
mod native;
use filesystem::FilesystemCompletionReceipt;
use native::NativeCompletionReceipt;
pub(super) use native::{NativeCompletionKey, NativeCompletionPhase};
mod joined;
use joined::RetainedJoinedExecution;
mod claim;
mod publication;
use claim::CompletionProviderClaimDisposition;
mod settlement;
use settlement::CompletionFailureAudit;
pub(crate) use settlement::CompletionSettlementDisposition;
pub(in crate::runtime::agent) use settlement::CompletionSettlementIntent;

/// Exact actor-issued delivery generation, distinct from presentation text/IDs.
pub(super) type ExternalCompletionKey = (String, String, String);

/// Entered/accepted stages are deliberately distinct for nonidempotent gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExternalCompletionPhase {
    Issued,
    OutcomeRetained,
    Projection,
    CanonicalRetained,
    ContextEntered,
    ContextCommitted,
    /// The current required MCP audit writer refused before append entry.
    AuditPolicyRefused,
    AuditEntered,
    AuditAccepted,
    HooksEntered,
    HooksAccepted,
    ProgressPublication,
    ResultPublication,
    TracePublication,
    PublicationHeld,
    PublicationAccepted,
}

impl ExternalCompletionPhase {
    /// Fixed safe provenance for required failure evidence, never error text.
    fn stage_name(self) -> &'static str {
        match self {
            Self::Issued => "external_issued",
            Self::OutcomeRetained => "external_outcome_retained",
            Self::Projection => "external_projection",
            Self::CanonicalRetained => "external_canonical_retained",
            Self::ContextEntered => "external_context_entered",
            Self::ContextCommitted => "external_context_committed",
            Self::AuditPolicyRefused => "external_audit_policy_refused",
            Self::AuditEntered => "external_audit_entered",
            Self::AuditAccepted => "external_audit_accepted",
            Self::HooksEntered => "external_hooks_entered",
            Self::HooksAccepted => "external_hooks_accepted",
            Self::ProgressPublication => "external_progress_publication",
            Self::ResultPublication => "external_result_publication",
            Self::TracePublication => "external_trace_publication",
            Self::PublicationHeld => "external_publication_held",
            Self::PublicationAccepted => "external_publication_accepted",
        }
    }
}

/// Frozen original actor binding; matching a public pane/CID alone is insufficient.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalCompletionOwner {
    turn_id: String,
    agent_id: String,
    pane_id: String,
    conversation_id: String,
    group: mez_agent::ContextExecutionGroupId,
    action_id: String,
    action_type: String,
    ordinal: usize,
    attempt: String,
}

/// One current admitted attempt, with raw outcome only until canonical transfer.
struct ExternalCompletionReceipt {
    owner: ExternalCompletionOwner,
    /// Search facts owned by this exact attempt, not by the rendered result.
    search_exchange: Option<
        std::sync::Arc<
            std::sync::OnceLock<crate::integrations::agent::network::SearchExchangeMetrics>,
        >,
    >,
    /// Captured at actor issuance, never inferred from the callback or pane mode.
    staged_budget_claim: bool,
    /// Actor-owned proof that preflight refused before worker release.
    local_mcp_refusal: bool,
    /// Original automatic MCP offer, independent of the current scheduler state.
    search_mcp_offer: Option<std::sync::Weak<()>>,
    /// A failed installation, not ordinary pane-first ordering or a trace diagnostic.
    search_prerequisite_install_failed: bool,
    /// Original writer-qualified root, independent of the live pane binding.
    budget_root: Option<RootKey>,
    budget_custody: Option<crate::runtime::RuntimeExternalBudgetCustody>,
    detached_archive: Option<
        Box<(
            AgentTurnRecord,
            super::bookkeeping::RuntimeBookkeepingTranscriptReadWork,
        )>,
    >,
    detached_archive_witness:
        Option<crate::runtime::persistence::RuntimeCompletionCandidateWitness>,
    detached_budget_external: bool,
    joined_without_outcome: bool,
    phase: ExternalCompletionPhase,
    raw: Option<Box<RuntimeApprovedExternalActionOutcome>>,
    /// Original typed diagnostic clone preserves policy/effect flags exactly.
    failure: Option<Box<MezError>>,
    /// Local cleanup failure does not overwrite an independent archive refusal.
    detached_stdio_failure: Option<Box<MezError>>,
    /// Optional installation failure is not required-gate acceptance/failure.
    publication_failure: Option<Box<MezError>>,
    /// Trace is optional and attempted once; entered is not an install receipt.
    trace_attempted: bool,
}

impl fmt::Debug for ExternalCompletionReceipt {
    /// Redacts payload/error text from generic component debug formatting.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalCompletionReceipt")
            .field("owner", &self.owner)
            .field("phase", &self.phase)
            .field("has_raw", &self.raw.is_some())
            .field(
                "failure_kind",
                &self.failure.as_ref().map(|error| error.kind()),
            )
            .finish()
    }
}

/// Receipts belong to existing admitted active execution slots, not history.
#[derive(Default)]
pub(super) struct RuntimeCompletionSettlements {
    /// Internal actor root enables original native message-source deferral.
    message_storage_enabled: bool,
    /// Only an actor with a live admission pump may retain unissued sends.
    message_pressure_enabled: bool,
    #[cfg(test)]
    short_pressure_deadline: bool,
    #[cfg(test)]
    pressure_barrier: Option<(usize, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    /// Shutdown fences fresh semantic sources without revoking issued custody.
    message_storage_stopping: bool,
    /// FIFO allocation for bounded native source admission.
    next_message_source: u64,
    /// Last recipient in each admission class, plus accepted reply burst.
    message_rotation: messages::AdmissionRotation,
    /// Actual original group identities awaiting fair scheduler re-admission.
    message_continuations: BTreeMap<String, std::sync::Arc<()>>,
    /// Exact original message sources share group lifetime and failed backing.
    messages: BTreeMap<(String, String), Box<messages::MessageCompletionReceipt>>,
    /// One optional unaccepted bridge source shares the semantic-source budget.
    bridge_source: Option<Box<messages::bridge::BridgeSource>>,
    external: BTreeMap<ExternalCompletionKey, Box<ExternalCompletionReceipt>>,
    native: BTreeMap<NativeCompletionKey, Box<NativeCompletionReceipt>>,
    /// Filesystem-native receipts share original group gates without shell facts.
    filesystem: BTreeMap<ExternalCompletionKey, Box<FilesystemCompletionReceipt>>,
    /// Active execution slots only; a required failure fences new work before
    /// failed owners could accumulate into a historical completion archive.
    groups: BTreeMap<String, Box<CompletionGroup>>,
    /// Quiescent original task groups, bounded by their outstanding joins.
    joined_sources:
        BTreeMap<(String, mez_agent::ContextExecutionGroupId), Box<RetainedJoinedExecution>>,
    /// First required failure, never an optional publication installation error.
    critical_failure: Option<std::sync::Arc<MezError>>,
    /// An exact external refusal may make a sibling claim unavailable without
    /// opening the shared admission fence. No other required failure may use it.
    external_claim_refusal_owner: Option<std::sync::Weak<()>>,
    /// A nested lifecycle drain cannot enter the same publication pump twice.
    publication_pump_active: bool,
    /// Isolated lost-ack fault after the unchanged audit append returns.
    #[cfg(test)]
    reject_failure_audit_ack_for_tests: bool,
    /// Observational only: the actual admission error before refusal settlement.
    #[cfg(test)]
    provider_lease_refusal_for_tests: Option<(String, u64, MezError)>,
    /// One isolated real-boundary fault; never a production admission input.
    #[cfg(test)]
    provider_handoff_fault_for_tests: Option<&'static str>,
    /// Consumed after original shutdown observations, before descendant work.
    #[cfg(test)]
    shutdown_fault_for_tests: Option<MezError>,
    /// One isolated caller/helper entry cut, consumed only by its fixed stage.
    #[cfg(test)]
    pane_retention_fault_for_tests: Option<(&'static str, MezError)>,
}

impl fmt::Debug for RuntimeCompletionSettlements {
    /// Retained full typed errors stay live but never enter generic debug text.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeCompletionSettlements")
            .field("messages", &self.messages)
            .field("external", &self.external)
            .field("native", &self.native)
            .field("filesystem", &self.filesystem)
            .field("groups", &self.groups)
            .field("joined_sources", &self.joined_sources)
            .field(
                "critical_failure_kind",
                &self.critical_failure.as_ref().map(|error| error.kind()),
            )
            .finish()
    }
}

impl RuntimeSessionService {
    /// Preserves a bounded optional diagnostic on an existing receipt without
    /// changing required failure truth or authorizing any publication replay.
    pub(crate) fn note_completion_optional_error(&mut self, turn_id: &str, result: Result<()>) {
        let Err(error) = result else {
            return;
        };
        if let Some(receipt) = self
            .agent
            .completion_settlements
            .external
            .values_mut()
            .find(|receipt| receipt.owner.turn_id == turn_id)
        {
            receipt.publication_failure = Some(Box::new(error));
        } else if let Some(receipt) = self
            .agent
            .completion_settlements
            .native
            .values_mut()
            .find(|receipt| receipt.owner.turn_id == turn_id)
        {
            receipt.publication_failure = Some(Box::new(error));
        } else if let Some(group) = self.agent.completion_settlements.groups.get_mut(turn_id) {
            group.publication_failure = Some(Box::new(error));
        }
    }

    /// A required original-archive failure fences NEW work while its existing
    /// immutable candidate remains owned; admitted callbacks/cancel/reap stay open.
    pub(in crate::runtime::agent) fn record_completion_archive_failure(
        &mut self,
        error: &MezError,
    ) {
        self.fence_unsettled_provider_pressure(error);
    }

    /// Fallback for a refused handoff whose exact negative owner could not be
    /// proven terminal. Keep a separately recorded required failure primary at
    /// the shared fence; the original group still retains the pressure cause.
    pub(crate) fn fence_unsettled_provider_pressure(&mut self, error: &MezError) {
        let settlements = &mut self.agent.completion_settlements;
        settlements.external_claim_refusal_owner = None;
        settlements
            .critical_failure
            .get_or_insert_with(|| std::sync::Arc::new(error.clone()));
    }

    /// Captures authoritative current group/action metadata before worker release.
    /// Missing or inconsistent group ownership fails before physical dispatch.
    pub(super) fn reserve_external_completion(
        &mut self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
        staged_budget_claim: bool,
        budget_root: Option<RootKey>,
    ) -> Result<()> {
        let owner = self.external_completion_owner(turn_id, action_id, attempt)?;
        self.reserve_completion_group(turn_id, &owner.group)?;
        if self
            .agent
            .completion_settlements
            .external
            .values()
            .any(|receipt| receipt.owner.turn_id == turn_id && receipt.owner.group != owner.group)
        {
            return Err(MezError::invalid_state(
                "previous execution completion still owns settlement",
            ));
        }
        let key = (
            turn_id.to_string(),
            action_id.to_string(),
            attempt.to_string(),
        );
        if self
            .agent
            .completion_settlements
            .external
            .contains_key(&key)
        {
            return Err(MezError::invalid_state(
                "external completion attempt is already reserved",
            ));
        }
        self.record_completion_issued_attempt(turn_id, action_id, attempt)?;
        let search_mcp_offer = self
            .agent
            .pending_approved_external_actions
            .get(&(turn_id.to_string(), action_id.to_string()))
            .filter(|offer| {
                owner.action_type == "mcp_call"
                    && offer.original_search_mcp_sibling
                    && offer.schema_generation.is_some()
            })
            .map(|offer| std::sync::Arc::downgrade(&offer.identity));
        let detached_archive = budget_root.as_ref().and_then(|_| {
            let group = self.agent.completion_settlements.groups.get(turn_id)?;
            match &group.transcript {
                retirement::CompletionTranscriptTarget::Original { read, .. } => {
                    Some(Box::new((group.turn.clone(), read.as_ref().clone())))
                }
                retirement::CompletionTranscriptTarget::NoPersistencePolicy(_) => None,
            }
        });
        self.agent.completion_settlements.external.insert(
            key,
            Box::new(ExternalCompletionReceipt {
                search_exchange: (owner.action_type == "web_search").then(Default::default),
                owner,
                staged_budget_claim,
                local_mcp_refusal: false,
                search_mcp_offer,
                search_prerequisite_install_failed: false,
                budget_root,
                budget_custody: None,
                detached_archive,
                detached_archive_witness: None,
                detached_budget_external: false,
                joined_without_outcome: false,
                phase: ExternalCompletionPhase::Issued,
                raw: None,
                failure: None,
                detached_stdio_failure: None,
                publication_failure: None,
                trace_attempted: false,
            }),
        );
        Ok(())
    }

    /// Positive evidence only: a retained original external receipt still owns
    /// settlement. Absence proves neither transport retirement nor archive ACK.
    pub(in crate::runtime::agent) fn external_budget_settlement_pending(
        &self,
        root: &RootKey,
    ) -> bool {
        self.pending_budget_external_roots()
            .any(|owner| owner == root)
    }

    /// Iterates frozen root identities, never the current pane membership.
    pub(in crate::runtime::agent) fn pending_budget_external_roots(
        &self,
    ) -> impl Iterator<Item = &RootKey> {
        self.agent
            .completion_settlements
            .external
            .values()
            .filter_map(|receipt| receipt.budget_root.as_ref())
    }

    /// Includes both original group locations without sampling live membership.
    pub(in crate::runtime::agent) fn pending_budget_group_archive_roots(
        &self,
    ) -> impl Iterator<Item = &RootKey> {
        let settlements = &self.agent.completion_settlements;
        settlements
            .groups
            .values()
            .filter_map(|group| group.pending_budget_archive_root())
            .chain(
                settlements
                    .joined_sources
                    .values()
                    .filter_map(|source| source.pending_budget_archive_root()),
            )
    }

    /// Bound original claims including stopped attempts whose effects remain unresolved.
    pub(super) fn external_budget_custody_available(&self, root: &RootKey) -> bool {
        const MAX_EXTERNAL_BUDGET_RECEIPTS_PER_ROOT: usize = 64;
        self.agent
            .completion_settlements
            .external
            .values()
            .filter(|receipt| receipt.budget_root.as_ref() == Some(root))
            .take(MAX_EXTERNAL_BUDGET_RECEIPTS_PER_ROOT)
            .count()
            < MAX_EXTERNAL_BUDGET_RECEIPTS_PER_ROOT
    }

    /// Creates custody only for a dispatch actually transferred to the host.
    pub(super) fn bind_external_budget_custody(
        &mut self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> Option<crate::runtime::RuntimeExternalBudgetCustody> {
        let receipt = self.agent.completion_settlements.external.get_mut(&(
            turn_id.to_owned(),
            action_id.to_owned(),
            attempt.to_owned(),
        ))?;
        receipt.budget_root.as_ref()?;
        let custody = crate::runtime::RuntimeExternalBudgetCustody::default();
        receipt.budget_custody = Some(custody.clone());
        Some(custody)
    }

    /// Revoke projection separately from the original exchange's result owner.
    pub(super) fn detach_issued_budget_external_receipts(&mut self, turn_id: &str) {
        for receipt in self.agent.completion_settlements.external.values_mut() {
            if receipt.owner.turn_id == turn_id
                && receipt.phase == ExternalCompletionPhase::Issued
                && receipt.budget_custody.is_some()
            {
                receipt.detached_budget_external = true;
            }
        }
    }

    /// The existing cleanup timer observes detached HTTP handoffs even if
    /// Stop preceded the loss. Ordinary joins and MCP leases are not eligible.
    pub(in crate::runtime) fn detached_http_handoff_cleanup_needed(&self) -> bool {
        self.agent
            .completion_settlements
            .external
            .values()
            .any(|receipt| {
                receipt.detached_budget_external
                    && receipt.phase == ExternalCompletionPhase::Issued
                    && receipt
                        .budget_custody
                        .as_ref()
                        .is_some_and(|custody| custody.awaits_http_handoff_retirement())
            })
    }

    /// Retires only detached, positively abandoned attempts, without an
    /// executor outcome, publication or permission to retry the action.
    pub(in crate::runtime) fn retire_detached_abandoned_http_handoffs(&mut self) -> usize {
        let abandoned: Vec<_> = self
            .agent
            .completion_settlements
            .external
            .iter()
            .filter(|(_, receipt)| {
                receipt.detached_budget_external
                    && receipt.phase == ExternalCompletionPhase::Issued
                    && receipt
                        .budget_custody
                        .as_ref()
                        .is_some_and(|custody| custody.abandoned_before_enrollment())
            })
            .map(|(key, _)| key.clone())
            .collect();
        let retired = abandoned.len();
        for (turn, action, attempt) in abandoned {
            self.discard_issued_external_completion(&turn, &action, &attempt);
        }
        retired
    }

    /// Accepts only the registered join's first result. A stopped stdio
    /// transport stays with the exact exchange as cleanup-only custody, never
    /// returning to the live registry. Its raw result is retained separately.
    pub(crate) fn complete_joined_budget_external_action(
        &mut self,
        key: ExternalCompletionKey,
        delivered: crate::runtime::RuntimeExternalBudgetCustody,
    ) -> Result<(bool, Option<MezError>)> {
        let Some(receipt) = self.agent.completion_settlements.external.get_mut(&key) else {
            return Ok((false, None));
        };
        if receipt.phase != ExternalCompletionPhase::Issued {
            return Ok((false, None));
        }
        let Some(outcome) = receipt
            .budget_custody
            .as_ref()
            .and_then(|custody| custody.take_joined(&delivered))
        else {
            return Ok((false, None));
        };
        let Some(mut outcome) = outcome else {
            receipt.joined_without_outcome = true;
            return Ok((false, None));
        };
        if (
            outcome.turn_id.as_str(),
            outcome.action_id.as_str(),
            outcome.attempt.as_str(),
        ) != (key.0.as_str(), key.1.as_str(), key.2.as_str())
        {
            receipt.joined_without_outcome = true;
            return Err(MezError::invalid_state(
                "joined external result has a foreign attempt",
            ));
        }
        if receipt.detached_budget_external {
            if let Some((_, crate::runtime::RuntimeMcpTransport::Stdio(connection))) =
                outcome.mcp_transport.take()
            {
                delivered.retain_detached_stdio(connection);
            }
            receipt.raw = Some(outcome);
            receipt.phase = ExternalCompletionPhase::OutcomeRetained;
            self.queue_detached_budget_external_archive(&key);
            return Ok((true, None));
        }
        let original = self
            .agent
            .completion_settlements
            .groups
            .get(&key.0)
            .filter(|group| group.group == receipt.owner.group && group.primary_failure.is_none())
            .map(|group| group.identity.clone());
        let result = self.apply_approved_external_worker_outcome(*outcome);
        self.classify_external_completion(&key, original, result)
    }

    /// Archives only locally observed result facts; the original interrupted
    /// execution and its live authority remain unchanged.
    fn queue_detached_budget_external_archive(&mut self, key: &ExternalCompletionKey) {
        let Some(receipt) = self.agent.completion_settlements.external.get_mut(key) else {
            return;
        };
        let (Some((turn, read)), Some(outcome)) =
            (receipt.detached_archive.as_deref(), receipt.raw.as_deref())
        else {
            return;
        };
        let accepted = Self::detached_external_bookkeeping_candidate(turn, read.clone(), outcome)
            .and_then(|candidate| {
                self.persistence
                    .retain_completion_bookkeeping_candidate(candidate)
            });
        let generation = match accepted {
            Ok(accepted) => {
                let witness = accepted.witness();
                receipt.detached_archive_witness = Some(witness.clone());
                receipt.detached_archive = None;
                witness.generation()
            }
            Err(error) => {
                receipt.failure = Some(Box::new(error));
                return;
            }
        };
        if !self.persistence.transcript_uses_adapter()
            && let Err(error) = self.complete_completion_candidate_inline(generation)
            && let Some(receipt) = self.agent.completion_settlements.external.get_mut(key)
        {
            receipt.failure = Some(Box::new(error));
        }
        self.retire_archived_detached_budget_external_receipts();
    }

    /// Rechecks only the original exchange after off-actor retirement.
    /// No result application, scheduling, or reoffer occurs on this path.
    pub(crate) fn observe_budget_external_stdio_retirement(
        &mut self,
        key: &ExternalCompletionKey,
        delivered: &crate::runtime::RuntimeExternalBudgetCustody,
    ) -> bool {
        let Some(receipt) = self.agent.completion_settlements.external.get_mut(key) else {
            return false;
        };
        if !receipt.detached_budget_external
            || !receipt
                .budget_custody
                .as_ref()
                .is_some_and(|custody| custody.is_same_exchange(delivered))
        {
            return false;
        }
        if let Some(error) = delivered.detached_stdio_failure() {
            if receipt.detached_stdio_failure.is_some() {
                return false;
            }
            receipt.detached_stdio_failure = Some(Box::new(error));
            // This notice carries no tool result, server configuration, or
            // current pane authority. The receipt retains the exact cause.
            eprintln!(
                "mezzanine: original budget MCP stdio cleanup failed; settlement remains pending"
            );
            return true;
        }
        if !delivered.has_clean_detached_stdio_retirement() {
            return false;
        }
        self.retire_archived_detached_budget_external_receipts();
        true
    }

    /// Releases original raw custody only after the exact positive append ACK
    /// and, when present, local stdio reader joins and direct-child wait.
    pub(in crate::runtime) fn retire_archived_detached_budget_external_receipts(&mut self) {
        self.agent
            .completion_settlements
            .external
            .retain(|_, receipt| {
                !(receipt
                    .detached_archive_witness
                    .as_ref()
                    .is_some_and(|witness| witness.checked_source().append_settled())
                    && receipt
                        .budget_custody
                        .as_ref()
                        .is_none_or(|custody| custody.detached_stdio_is_settled()))
            });
    }

    /// Separates a newly recorded, original MCP policy refusal from an
    /// unqualified completion error. A refusal is not audit or archive acceptance.
    pub(crate) fn complete_external_action_with_retained_refusal(
        &mut self,
        outcome: RuntimeApprovedExternalActionOutcome,
    ) -> Result<(bool, Option<MezError>)> {
        let key = (
            outcome.turn_id.clone(),
            outcome.action_id.clone(),
            outcome.attempt.clone(),
        );
        // Capture eligibility before delivery. A duplicate or stale outcome
        // cannot borrow a refusal retained by an earlier callback.
        let original = self
            .agent
            .completion_settlements
            .external
            .get(&key)
            .filter(|receipt| {
                receipt.phase == ExternalCompletionPhase::Issued
                    && receipt.budget_custody.is_none()
                    && !receipt.staged_budget_claim
            })
            .and_then(|receipt| {
                let group = self.agent.completion_settlements.groups.get(&key.0)?;
                (group.group == receipt.owner.group && group.primary_failure.is_none())
                    .then(|| group.identity.clone())
            });
        let result = self.complete_approved_external_action(outcome);
        self.classify_external_completion(&key, original, result)
    }

    /// Only a newly retained refusal on the original group and attempt is local.
    fn classify_external_completion(
        &mut self,
        key: &ExternalCompletionKey,
        original: Option<std::sync::Arc<()>>,
        result: Result<bool>,
    ) -> Result<(bool, Option<MezError>)> {
        match result {
            Ok(applied) => Ok((applied, None)),
            Err(error) => {
                if let Some(original) = original
                    && let Some(group) = self.agent.completion_settlements.groups.get(&key.0)
                    && std::sync::Arc::ptr_eq(&original, &group.identity)
                    && group
                        .context_committed
                        .contains(&(key.1.clone(), key.2.clone()))
                    && let Some(receipt) = self.agent.completion_settlements.external.get(key)
                    && receipt.owner.group == group.group
                    && receipt.phase == ExternalCompletionPhase::AuditPolicyRefused
                    && receipt.failure.is_some()
                    && let Some(first) = group.primary_failure.as_ref()
                    && first.stage == ExternalCompletionPhase::AuditPolicyRefused.stage_name()
                    && first.action_id.as_deref() == Some(key.1.as_str())
                    && first.attempt.as_deref() == Some(key.2.as_str())
                {
                    // Keep the bounded group and canonical backing in their
                    // existing slots; issued siblings still own their delivery.
                    if self
                        .agent
                        .completion_settlements
                        .critical_failure
                        .as_ref()
                        .is_some_and(|critical| std::sync::Arc::ptr_eq(critical, &first.error))
                    {
                        self.agent
                            .completion_settlements
                            .external_claim_refusal_owner =
                            Some(std::sync::Arc::downgrade(&original));
                    }
                    return Ok((false, Some((*first.error).clone())));
                }
                Err(error)
            }
        }
    }

    /// The ordinary callback cannot substitute result bytes for a joined exchange.
    pub(super) fn external_completion_requires_join(
        &self,
        outcome: &RuntimeApprovedExternalActionOutcome,
    ) -> bool {
        self.agent
            .completion_settlements
            .external
            .get(&(
                outcome.turn_id.clone(),
                outcome.action_id.clone(),
                outcome.attempt.clone(),
            ))
            .is_some_and(|receipt| receipt.budget_custody.is_some())
    }

    pub(super) fn mark_external_local_mcp_refusal(
        &mut self,
        key: &ExternalCompletionKey,
    ) -> Result<()> {
        let receipt = self
            .agent
            .completion_settlements
            .external
            .get_mut(key)
            .filter(|receipt| {
                receipt.owner.action_type == "mcp_call"
                    && receipt.phase == ExternalCompletionPhase::Issued
                    && receipt.budget_custody.is_none()
            })
            .ok_or_else(|| {
                MezError::invalid_state("local MCP refusal has no untransferred receipt")
            })?;
        receipt.local_mcp_refusal = true;
        Ok(())
    }

    pub(super) fn external_completion_is_local_mcp_refusal(
        &self,
        key: &ExternalCompletionKey,
    ) -> bool {
        self.agent
            .completion_settlements
            .external
            .get(key)
            .is_some_and(|receipt| receipt.local_mcp_refusal)
    }

    /// Reads the issuance domain from the exact original attempt.
    pub(super) fn external_completion_has_staged_budget_claim(
        &self,
        key: &ExternalCompletionKey,
    ) -> Result<bool> {
        self.agent
            .completion_settlements
            .external
            .get(key)
            .map(|receipt| receipt.staged_budget_claim)
            .ok_or_else(|| MezError::invalid_state("external completion owner is unavailable"))
    }

    /// An optional follow-up diagnostic must not change completion phase or
    /// attach to a different external attempt in the same turn.
    pub(super) fn note_external_completion_diagnostic_error(
        &mut self,
        key: &ExternalCompletionKey,
        result: Result<()>,
    ) {
        if let Err(error) = result
            && let Some(receipt) = self.agent.completion_settlements.external.get_mut(key)
        {
            receipt
                .publication_failure
                .get_or_insert_with(|| Box::new(error));
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_external_completion_diagnostic_for_tests(
        &mut self,
        key: &ExternalCompletionKey,
        error: MezError,
    ) -> Result<()> {
        self.reserve_external_completion(&key.0, &key.1, &key.2, true, None)?;
        self.note_external_completion_diagnostic_error(key, Err(error));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn external_completion_diagnostic_for_tests(
        &self,
        key: &ExternalCompletionKey,
    ) -> Option<&MezError> {
        self.agent
            .completion_settlements
            .external
            .get(key)?
            .publication_failure
            .as_deref()
    }

    /// Builds a frozen owner from canonical actor state, never worker labels.
    fn external_completion_owner(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> Result<ExternalCompletionOwner> {
        self.completion_owner(turn_id, action_id, attempt, false)
    }

    /// Paint may settle under an exact human pause; this does not admit a new
    /// worker delivery or permit continuation through that pause.
    fn completion_owner(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
        allow_human_pause: bool,
    ) -> Result<ExternalCompletionOwner> {
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .ok_or_else(|| MezError::invalid_state("completion turn owner is unavailable"))?;
        let pending_mcp_writer = self
            .agent
            .pending_approved_external_actions
            .get(&(turn_id.to_string(), action_id.to_string()))
            .is_some_and(|offer| {
                offer.original_search_mcp_sibling
                    && offer.schema_generation.is_some()
                    && offer
                        .budget_claim
                        .as_ref()
                        .is_some_and(|claim| claim.transferred())
            });
        let issued = self.agent.completion_settlements.external.get(&(
            turn_id.to_string(),
            action_id.to_string(),
            attempt.to_string(),
        ));
        if turn.state != AgentTurnState::Running
            && !(turn.state == AgentTurnState::Blocked
                && ((allow_human_pause && self.agent_turn_is_human_paused(turn_id))
                    || self.search_network_prerequisite_on_blocked_turn(turn_id, action_id)
                    || (pending_mcp_writer
                        && self.search_mcp_slot_on_blocked_turn(turn_id, action_id, false))
                    || (allow_human_pause
                        && (self.search_network_publication_on_blocked_turn(turn_id, action_id)
                            // Denial removes the last blocked slot, but the exact
                            // already-settled receipt below still owns its paint.
                            || (self.search_pane_denial_pending(turn_id)
                                && self.agent_turn_executions().get(turn_id).is_some_and(
                                    |execution| {
                                        execution.terminal_state == AgentTurnState::Failed
                                            && execution.action_results.iter().any(|result| {
                                                result.action_id == action_id && result.is_terminal()
                                            })
                                    },
                                ))
                            || (self.search_mcp_slot_on_blocked_turn(turn_id, action_id, true)
                                && issued.is_some_and(|receipt| {
                                    receipt.search_mcp_offer.is_some()
                                        && receipt.budget_root.is_some()
                                        && self.external_search_offer_matches_pending(receipt)
                                })))
                        && self.agent.completion_settlements.external.iter().any(
                            |(key, receipt)| {
                                key.0 == turn_id
                                    && key.1 == action_id
                                    && key.2 == attempt
                                    && receipt.raw.is_none()
                                    && receipt.failure.is_none()
                                    && matches!(
                                        receipt.phase,
                                        ExternalCompletionPhase::AuditAccepted
                                            | ExternalCompletionPhase::ProgressPublication
                                            | ExternalCompletionPhase::ResultPublication
                                            | ExternalCompletionPhase::TracePublication
                                            | ExternalCompletionPhase::PublicationHeld
                                            | ExternalCompletionPhase::PublicationAccepted
                                    )
                            },
                        ))
                    || self
                        .agent
                        .agent_scheduler
                        .waiting_turns()
                        .any(|work| work.turn_id == turn_id)))
        {
            return Err(MezError::invalid_state(
                "completion turn binding is retired",
            ));
        }
        let session = self.agent_shell_store().get(&turn.pane_id).ok_or_else(|| {
            MezError::invalid_state("completion conversation owner is unavailable")
        })?;
        if session.session_id != turn.conversation_id {
            return Err(MezError::invalid_state(
                "completion conversation binding changed",
            ));
        }
        let execution = self
            .agent_turn_executions()
            .get(turn_id)
            .ok_or_else(|| MezError::invalid_state("completion execution owner is unavailable"))?;
        let (ordinal, action) = execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| {
                batch
                    .actions
                    .iter()
                    .enumerate()
                    .find(|(_, action)| action.id == action_id)
            })
            .ok_or_else(|| MezError::invalid_state("completion action owner is unavailable"))?;
        let group = self
            .agent
            .agent_execution_groups_by_turn
            .get(turn_id)
            .and_then(|groups| groups.get(action_id))
            .cloned()
            .ok_or_else(|| MezError::invalid_state("completion canonical group is unavailable"))?;
        if super::provider_execution::provider_log_execution_group_id(execution)? != group {
            return Err(MezError::invalid_state(
                "completion execution group differs from canonical owner",
            ));
        }
        Ok(ExternalCompletionOwner {
            turn_id: turn_id.to_string(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            group,
            action_id: action_id.to_string(),
            action_type: action.action_type().to_string(),
            ordinal,
            attempt: attempt.to_string(),
        })
    }

    /// Validates the full frozen issued owner before outcome acceptance.
    pub(super) fn issued_external_completion_is_current(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> bool {
        let key = (
            turn_id.to_string(),
            action_id.to_string(),
            attempt.to_string(),
        );
        self.agent
            .completion_settlements
            .external
            .get(&key)
            .is_some_and(|receipt| {
                receipt.phase == ExternalCompletionPhase::Issued
                    && self.external_search_offer_matches_pending(receipt)
                    && self
                        .external_completion_owner(turn_id, action_id, attempt)
                        .is_ok_and(|current| current == receipt.owner)
            })
    }

    /// Identifies whether a pending slot still belongs to this original group,
    /// so stale completion cleanup cannot remove a replacement group's work.
    pub(super) fn external_completion_pending_group_is_current(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> bool {
        let key = (
            turn_id.to_string(),
            action_id.to_string(),
            attempt.to_string(),
        );
        self.agent
            .completion_settlements
            .external
            .get(&key)
            .is_some_and(|receipt| {
                self.external_search_offer_matches_pending(receipt)
                    && self
                        .agent
                        .agent_execution_groups_by_turn
                        .get(turn_id)
                        .and_then(|groups| groups.get(action_id))
                        == Some(&receipt.owner.group)
            })
    }

    /// If pending custody still exists, it must be the original allocation.
    /// After transfer only the frozen receipt remains; the weak need not upgrade.
    fn external_search_offer_matches_pending(&self, receipt: &ExternalCompletionReceipt) -> bool {
        receipt.search_mcp_offer.as_ref().is_none_or(|original| {
            self.agent
                .pending_approved_external_actions
                .get(&(
                    receipt.owner.turn_id.clone(),
                    receipt.owner.action_id.clone(),
                ))
                .is_none_or(|offer| {
                    std::sync::Weak::ptr_eq(original, &std::sync::Arc::downgrade(&offer.identity))
                })
        })
    }

    /// Distinguishes an exact retained duplicate from a new delivery. Original
    /// mandatory failure remains an Err; no phase/effect is retried here.
    pub(super) fn external_completion_duplicate(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> Result<Option<bool>> {
        let key = (
            turn_id.to_string(),
            action_id.to_string(),
            attempt.to_string(),
        );
        let Some(receipt) = self.agent.completion_settlements.external.get(&key) else {
            return Ok(None);
        };
        if receipt.phase == ExternalCompletionPhase::Issued {
            return Ok(None);
        }
        if let Some(error) = &receipt.failure {
            return Err((**error).clone());
        }
        let current = self.external_completion_owner(turn_id, action_id, attempt);
        if !current.is_ok_and(|current| current == receipt.owner) {
            return Ok(Some(false));
        }
        Ok(Some(false))
    }

    /// Checks the original source captured before ordinary provider failure
    /// blocked the turn. Only an existing issued receipt may use this evidence;
    /// it cannot qualify live execution, projection or completion publication.
    fn provider_failure_source_matches_external_owner(
        &self,
        owner: &ExternalCompletionOwner,
    ) -> bool {
        let Some((turn, execution)) = self.provider_failure_original_execution(&owner.turn_id)
        else {
            return false;
        };
        turn.turn_id == owner.turn_id
            && turn.agent_id == owner.agent_id
            && turn.pane_id == owner.pane_id
            && turn.conversation_id == owner.conversation_id
            && execution.request.turn_id == owner.turn_id
            && execution.request.agent_id == owner.agent_id
            && execution
                .response
                .action_batch
                .as_ref()
                .and_then(|batch| batch.actions.get(owner.ordinal))
                .is_some_and(|action| {
                    action.id == owner.action_id
                        && action.action_type() == owner.action_type.as_str()
                })
            && super::provider_execution::provider_log_execution_group_id(execution)
                .is_ok_and(|group| group == owner.group)
    }

    /// Moves a validated original outcome into its reserved slot. Once inserted,
    /// no fallible operation precedes caller retirement of matching claims.
    pub(super) fn retain_external_completion(
        &mut self,
        outcome: RuntimeApprovedExternalActionOutcome,
    ) -> Result<ExternalCompletionKey> {
        let key = (
            outcome.turn_id.clone(),
            outcome.action_id.clone(),
            outcome.attempt.clone(),
        );
        let current = self
            .external_completion_owner(&key.0, &key.1, &key.2)
            .or_else(|error| {
                // The original issued owner remains valid for raw custody after
                // refusal. Its immutable source cannot authorize a new execution.
                self.agent
                    .completion_settlements
                    .external
                    .get(&key)
                    .filter(|receipt| {
                        receipt.owner.turn_id == key.0
                            && receipt.owner.action_id == key.1
                            && receipt.owner.attempt == key.2
                            && self.provider_failure_source_matches_external_owner(&receipt.owner)
                    })
                    .map(|receipt| receipt.owner.clone())
                    .ok_or(error)
            });
        let receipt = self
            .agent
            .completion_settlements
            .external
            .get_mut(&key)
            .ok_or_else(|| MezError::invalid_state("external outcome has no admitted receipt"))?;
        if receipt.phase != ExternalCompletionPhase::Issued {
            return Err(MezError::invalid_state(
                "external outcome already has a retained settlement",
            ));
        }
        receipt.raw = Some(Box::new(outcome));
        receipt.phase = ExternalCompletionPhase::OutcomeRetained;
        if let Some(group) = self.agent.completion_settlements.groups.get_mut(&key.0) {
            group.observed.insert((key.1.clone(), key.2.clone()));
            group.source_changed();
        }
        let validation = current.and_then(|current| {
            if current == receipt.owner {
                Ok(())
            } else {
                Err(MezError::invalid_state(
                    "external outcome differs from reserved execution owner",
                ))
            }
        });
        if let Err(error) = validation {
            receipt.failure = Some(Box::new(error.clone()));
            self.record_completion_required_failure(
                &key.0,
                ExternalCompletionPhase::OutcomeRetained.stage_name(),
                Some(&key.1),
                Some(&key.2),
                &error,
            );
            return Err(error);
        }
        Ok(key)
    }

    /// Returns raw result by borrow; failed projection cannot consume its owner.
    #[cfg(test)]
    pub(crate) fn retained_external_outcome_for_tests(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> Option<Result<ActionResult>> {
        self.agent
            .completion_settlements
            .external
            .get(&(
                turn_id.to_string(),
                action_id.to_string(),
                attempt.to_string(),
            ))
            .and_then(|receipt| receipt.raw.as_ref())
            .map(|outcome| outcome.result.clone())
    }

    /// Reads an original successful raw result without acknowledging settlement.
    #[cfg(test)]
    pub(crate) fn retained_external_result_for_tests(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> Option<ActionResult> {
        self.agent
            .completion_settlements
            .external
            .get(&(
                turn_id.to_string(),
                action_id.to_string(),
                attempt.to_string(),
            ))
            .and_then(|receipt| receipt.raw.as_ref())
            .and_then(|outcome| outcome.result.as_ref().ok())
            .cloned()
    }

    /// Reads the original detached receipt, without consuming it or acknowledging settlement.
    #[cfg(test)]
    pub(crate) fn detached_external_receipt_for_tests(
        &self,
        key: &ExternalCompletionKey,
        root: &RootKey,
    ) -> Option<(bool, Option<Result<ActionResult>>)> {
        let receipt = self.agent.completion_settlements.external.get(key)?;
        if !receipt.detached_budget_external || receipt.budget_root.as_ref() != Some(root) {
            return None;
        }
        Some((
            receipt.joined_without_outcome,
            receipt.raw.as_ref().map(|outcome| outcome.result.clone()),
        ))
    }

    /// Returns raw result by borrow; failed projection cannot consume its owner.
    pub(super) fn retained_external_result(
        &self,
        key: &ExternalCompletionKey,
    ) -> Result<&Result<ActionResult>> {
        self.agent
            .completion_settlements
            .external
            .get(key)
            .and_then(|receipt| receipt.raw.as_ref())
            .map(|outcome| &outcome.result)
            .ok_or_else(|| MezError::invalid_state("retained external outcome is unavailable"))
    }

    pub(super) fn external_search_exchange(
        &self,
        key: &ExternalCompletionKey,
    ) -> Option<
        &std::sync::Arc<
            std::sync::OnceLock<crate::integrations::agent::network::SearchExchangeMetrics>,
        >,
    > {
        self.agent
            .completion_settlements
            .external
            .get(key)?
            .search_exchange
            .as_ref()
    }

    /// Returns the transport exactly once, without changing canonical ownership.
    pub(super) fn take_retained_mcp_transport(
        &mut self,
        key: &ExternalCompletionKey,
    ) -> Option<(String, crate::runtime::RuntimeMcpTransport)> {
        self.agent
            .completion_settlements
            .external
            .get_mut(key)
            .and_then(|receipt| receipt.raw.as_mut())
            .and_then(|outcome| outcome.mcp_transport.take())
    }

    /// Records one entered/accepted phase; failed required gates never resume.
    pub(super) fn external_completion_phase(
        &mut self,
        key: &ExternalCompletionKey,
        phase: ExternalCompletionPhase,
    ) -> Result<()> {
        let receipt = self
            .agent
            .completion_settlements
            .external
            .get_mut(key)
            .ok_or_else(|| MezError::invalid_state("external settlement owner is unavailable"))?;
        if let Some(error) = &receipt.failure {
            return Err((**error).clone());
        }
        receipt.phase = phase;
        if phase == ExternalCompletionPhase::CanonicalRetained {
            receipt.raw = None;
            self.invalidate_completion_handoff(&key.0);
        }
        if phase == ExternalCompletionPhase::ContextCommitted
            && let Some(group) = self.agent.completion_settlements.groups.get_mut(&key.0)
        {
            group
                .context_committed
                .insert((key.1.clone(), key.2.clone()));
            group.source_changed();
        }
        Ok(())
    }

    /// Preserves the original typed failure and entered phase without replay.
    pub(super) fn fail_external_completion(
        &mut self,
        key: &ExternalCompletionKey,
        error: &MezError,
    ) {
        let mut stage = None;
        if let Some(receipt) = self.agent.completion_settlements.external.get_mut(key) {
            stage = Some(receipt.phase.stage_name());
            receipt
                .failure
                .get_or_insert_with(|| Box::new(error.clone()));
        }
        if let Some(stage) = stage {
            self.record_completion_required_failure(
                &key.0,
                stage,
                Some(&key.1),
                Some(&key.2),
                error,
            );
        }
    }

    /// Checks original full source ownership, not merely matching displayed text.
    pub(super) fn external_result_publication_is_retained(
        &self,
        key: &ExternalCompletionKey,
        result: &ActionResult,
    ) -> bool {
        let Some(receipt) = self.agent.completion_settlements.external.get(key) else {
            return false;
        };
        let owner = &receipt.owner;
        let source_key = (
            owner.pane_id.clone(),
            owner.turn_id.clone(),
            owner.conversation_id.clone(),
            owner.group.clone(),
            owner.ordinal,
        );
        self.presentation
            .agent_queued_provider_results
            .get(&source_key)
            .is_some_and(|(action, retained, text, _, transaction, raw)| {
                action.id == owner.action_id
                    && action.action_type() == owner.action_type
                    && retained == result
                    && *text == result.content_text()
                    && transaction.is_none()
                    && !raw
            })
    }

    /// Retains optional publication truth without replaying or erasing a gate Err.
    pub(super) fn hold_external_publication(
        &mut self,
        key: &ExternalCompletionKey,
        error: &MezError,
    ) -> Result<()> {
        let receipt = self
            .agent
            .completion_settlements
            .external
            .get_mut(key)
            .ok_or_else(|| {
                MezError::invalid_state("publication settlement owner is unavailable")
            })?;
        if let Some(required) = &receipt.failure {
            return Err((**required).clone());
        }
        receipt.publication_failure = Some(Box::new(error.clone()));
        receipt.search_prerequisite_install_failed = true;
        receipt.phase = ExternalCompletionPhase::PublicationHeld;
        Ok(())
    }

    /// A dependent pane decision must not overtake this exact issued effect
    /// or a failed installation. Pane-first ordering by itself is not a hold.
    pub(super) fn search_prerequisite_receipt_pending(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        self.agent
            .completion_settlements
            .external
            .values()
            .any(|receipt| {
                let owner = &receipt.owner;
                owner.turn_id == turn_id
                    && owner.action_id == action_id
                    && (matches!(owner.action_type.as_str(), "web_search" | "fetch_url")
                        || receipt.search_mcp_offer.is_some())
                    && (receipt.phase == ExternalCompletionPhase::Issued
                        || receipt.search_prerequisite_install_failed)
                    && self.external_completion_pending_group_is_current(
                        turn_id,
                        action_id,
                        &owner.attempt,
                    )
                    && self
                        .agent
                        .completion_settlements
                        .groups
                        .get(turn_id)
                        .is_some_and(|group| group.group == owner.group && !group.paint_revoked)
            })
    }

    /// A settled sibling cannot schedule another provider across an earlier
    /// required completion gate, including when the sibling is native work.
    pub(crate) fn ensure_completion_required_gates_ready(&self, turn_id: &str) -> Result<()> {
        if let Some(error) = self.completion_group_failure(turn_id) {
            return Err(error);
        }
        if let Some(error) = self
            .agent
            .completion_settlements
            .external
            .values()
            .filter(|receipt| receipt.owner.turn_id == turn_id)
            .find_map(|receipt| receipt.failure.as_deref())
        {
            return Err(error.clone());
        }
        Ok(())
    }

    /// Only a qualified refusal that owns the first critical failure can
    /// turn a fresh claim on its original execution into ordinary unavailability.
    pub(super) fn external_claim_has_local_refusal(&self, turn_id: &str) -> bool {
        let settlements = &self.agent.completion_settlements;
        settlements
            .external_claim_refusal_owner
            .as_ref()
            .zip(settlements.groups.get(turn_id))
            .is_some_and(|(owner, group)| {
                std::sync::Weak::ptr_eq(owner, &std::sync::Arc::downgrade(&group.identity))
            })
    }

    /// A settled sibling cannot schedule another provider across an earlier
    /// required failure whose already-observed outcome still owns an obligation.
    pub(super) fn external_group_required_failure(
        &self,
        key: &ExternalCompletionKey,
    ) -> Option<MezError> {
        let owner = &self.agent.completion_settlements.external.get(key)?.owner;
        self.agent
            .completion_settlements
            .external
            .values()
            .filter(|receipt| {
                receipt.owner.turn_id == owner.turn_id && receipt.owner.group == owner.group
            })
            .find_map(|receipt| receipt.failure.as_deref().cloned())
    }

    /// Retires only an unused reservation after no dispatch/outcome was accepted.
    pub(super) fn discard_issued_external_completion(
        &mut self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) {
        let key = (
            turn_id.to_string(),
            action_id.to_string(),
            attempt.to_string(),
        );
        if self
            .agent
            .completion_settlements
            .external
            .get(&key)
            .is_some_and(|receipt| receipt.phase == ExternalCompletionPhase::Issued)
        {
            self.agent.completion_settlements.external.remove(&key);
            if let Some(group) = self.agent.completion_settlements.groups.get_mut(turn_id) {
                group
                    .issued
                    .remove(&(action_id.to_string(), attempt.to_string()));
            }
            self.refresh_budget_drain_transition_notices();
        }
    }

    /// Transfers settled per-action evidence back to the existing execution/context
    /// owner. Group lifecycle/forced retirement require their separate reviewed hook.
    pub(super) fn transfer_external_completion(
        &mut self,
        key: &ExternalCompletionKey,
    ) -> Result<()> {
        let receipt = self
            .agent
            .completion_settlements
            .external
            .get(key)
            .ok_or_else(|| MezError::invalid_state("external transfer owner is unavailable"))?;
        if receipt.phase != ExternalCompletionPhase::PublicationAccepted
            || receipt.failure.is_some()
        {
            return Err(MezError::invalid_state(
                "external completion is not ready for canonical transfer",
            ));
        }
        self.agent.completion_settlements.external.remove(key);
        self.retire_completion_group_after_transfer(&key.0);
        self.refresh_budget_drain_transition_notices();
        Ok(())
    }
}
