//! Single-head replay epochs on the existing canonical context store.
//!
//! This owner moves an AgentContext rather than maintaining a second model
//! history. Typed head identity and raw membership are controller metadata;
//! provider projection still reads the same checked canonical context. A head's
//! chronological anchor is only an ordering slot, never a covered raw origin.
//! Active instruction handles, pending groups and peer receipts protect exact
//! source. Only explicit task retirement makes instructions historical. Frozen
//! plans retain their parent and exact source; publication validates an isolated
//! candidate and adopts one head plus retained tail and post-frontier arrivals.
//!
//! This pure foundation performs no I/O, provider dispatch, billing or action
//! replay. Product cutover, durable epoch formats and user-selectable summary-free
//! policy belong to their adapters. Bare block reimport cannot reconstruct task
//! completion or replay membership; those require a typed durable witness.

use super::{
    AgentContext, AgentContextError, AgentContextResult, ContextBlock, ContextBlockOccurrenceId,
    ContextConversationAppend, ContextEventSequence, ContextExecutionGroupId,
    ContextExecutionProtection, ContextPlacement, ContextRetention, ContextSourceKind,
    ConversationEvent, StableContextBlock, context_block_is_compaction_summary,
};
use std::collections::{BTreeMap, BTreeSet};

mod types;
pub use types::*;
mod accounting;
use accounting::ReplayAccounting;
pub use accounting::{
    ReplayCompactionInputEstimates, ReplayEpochInputEstimates, ReplayProviderProjection,
};
mod checkpoint;
mod continuation;
pub(super) use continuation::ReplayEpochContinuation;
mod execution_state;
pub(super) use execution_state::ExecutionInterval;
pub use execution_state::ReplayExecutionState;
mod peer_state;
pub use peer_state::ReplayPeerState;
mod history_import;
mod lifecycle;
mod mcp_grants;
mod task_admission;
pub use checkpoint::ReplayEpochCheckpoint;
pub(crate) use mcp_grants::ReplayMcpRetrievalScope;
mod native_groups;
mod planning;
mod reentry;
use reentry::{ReplayCompactionReentry, ReplayCompactionReentryInput};
mod publication;
pub use publication::ReplayPreparedCompaction;
mod prefix_import;
mod source;
use source::{ReplayExecutionClosure, ReplaySourceLifecycle};
#[cfg(test)]
mod tests;

/// One head plus explicit raw members for a conversation's committed replay.
/// Context bytes have one mutable owner; metadata never grants execution rights.
#[derive(Clone, PartialEq, Eq)]
pub struct ReplayEpochContext {
    context: AgentContext,
    owner_identity: ReplayOwnerIdentity,
    conversation: ReplayConversationId,
    revision: ReplayEpochRevision,
    policy: ReplayHeadPolicy,
    head: Option<ReplaySummaryIdentity>,
    members: Vec<ReplayEpochMember>,
    accounting: ReplayAccounting,
    instruction_owners: BTreeMap<u64, BTreeSet<ContextEventSequence>>,
    next_instruction_owner: u64,
    /// Controller-minted source transitions; never restored from checkpoints.
    source_lifecycle: ReplaySourceLifecycle,
    /// Last handled closed-source/configuration signature, never replay authority.
    compaction_reentry: Option<ReplayCompactionReentry>,
}

impl ReplayEpochContext {
    /// Moves initial unsummarized canonical context into a summary-policy owner.
    /// Existing summary provenance rejects: labels cannot restore a replay head.
    /// Unowned exact instructions remain protected until explicitly bound.
    pub fn new(
        conversation: ReplayConversationId,
        context: AgentContext,
    ) -> AgentContextResult<Self> {
        Self::new_for_head_policy(conversation, context, ReplayHeadPolicy::Summary)
    }

    /// Creates the pure publication contract for an explicitly selected policy.
    /// This does not install a product mode, run a model, or infer omission from
    /// empty text. Product configuration/format selection remains adapter work.
    pub fn new_for_head_policy(
        conversation: ReplayConversationId,
        mut context: AgentContext,
        policy: ReplayHeadPolicy,
    ) -> AgentContextResult<Self> {
        if context.has_replay_owner() {
            return Err(AgentContextError::new(
                "initial replay source already has a live owner",
            ));
        }
        context.validate_durable().map_err(|_| {
            AgentContextError::new("initial replay source failed canonical validation")
        })?;
        if context
            .chronology()
            .iter()
            .any(|event| context_block_is_compaction_summary(event.block()))
        {
            return Err(AgentContextError::new(
                "initial replay owner requires unsummarized source",
            ));
        }
        let groups = context
            .chronology()
            .iter()
            .filter_map(|event| event.execution_group_id().cloned())
            .collect::<BTreeSet<_>>();
        for group in groups {
            // Observations have no execution obligation. Preserve any existing
            // protection, but do not mint a new interval for passive evidence.
            if context.execution_group_is_pending(&group)
                || !context.execution_group_is_observational(&group)
            {
                context.retain_pending_execution_group(&group)?;
            }
        }
        let peers = context
            .chronology()
            .iter()
            .filter(|event| event.block().source == ContextSourceKind::PeerMessage)
            .map(ConversationEvent::sequence)
            .collect::<Vec<_>>();
        for sequence in peers {
            context.retain_pending_peer_message(sequence)?;
        }
        let revision = ReplayEpochRevision(0);
        let members = context
            .chronology()
            .iter()
            .map(|event| ReplayEpochMember {
                origin: event.sequence(),
                occurrence_id: event.record().occurrence_id(),
                born_in: revision,
            })
            .collect();
        let mut owner = Self {
            context,
            owner_identity: ReplayOwnerIdentity::new(),
            conversation,
            revision,
            policy,
            head: None,
            members,
            accounting: ReplayAccounting::default(),
            instruction_owners: BTreeMap::new(),
            next_instruction_owner: 1,
            source_lifecycle: ReplaySourceLifecycle::default(),
            compaction_reentry: None,
        };
        owner.bind_mcp_retrieval_scope();
        owner.initialize_accounting()?;
        owner.validate_membership()?;
        Ok(owner)
    }

    /// Returns the sole canonical provider-facing context, without a mutable escape.
    pub fn context(&self) -> &AgentContext {
        &self.context
    }
    /// Returns the original conversation bound to this canonical owner.
    /// This descriptive identity grants no publication or execution authority.
    pub fn conversation_id(&self) -> &ReplayConversationId {
        &self.conversation
    }
    /// Returns the committed replay revision, independent of attempt generations.
    pub fn revision(&self) -> ReplayEpochRevision {
        self.revision
    }
    /// Returns the policy of the committed epoch, independently from current
    /// product configuration or a target policy in an uncommitted plan.
    pub fn head_policy(&self) -> ReplayHeadPolicy {
        self.policy
    }
    /// Returns the one current summary identity, if this policy has a head.
    pub fn head(&self) -> Option<&ReplaySummaryIdentity> {
        self.head.as_ref()
    }
    /// Returns current epoch membership, including inherited older-born raw tail.
    pub fn members(&self) -> &[ReplayEpochMember] {
        &self.members
    }

    /// Refreshes exact system/developer/project slots without touching raw source
    /// or the replay revision. A pending plan preserves the latest live slots.
    pub fn replace_stable_slots(
        &mut self,
        slots: Vec<StableContextBlock>,
    ) -> AgentContextResult<()> {
        *self = self.clone().with_replaced_stable_slots(slots)?;
        Ok(())
    }

    /// Refreshes stable slots on an unpublished owner without a rollback copy.
    /// Failure consumes the candidate and returns no replacement. Call
    /// [`Self::replace_stable_slots`] to preserve a live owner on failure.
    pub fn with_replaced_stable_slots(
        mut self,
        slots: Vec<StableContextBlock>,
    ) -> AgentContextResult<Self> {
        self.context
            .replace_candidate_stable_slots(slots)
            .map_err(|_| {
                AgentContextError::new(
                    "replay stable-prefix replacement failed canonical validation",
                )
            })?;
        self.refresh_accounting_stable()?;
        self.validate_membership()?;
        Ok(self)
    }

    /// Appends actual execution events and conservatively protects every touched
    /// group until its runtime owner explicitly finishes it. A later append to
    /// an old group reopens protection; model text cannot declare completion.
    pub fn append_execution_events(
        &mut self,
        events: impl IntoIterator<Item = ContextConversationAppend>,
    ) -> AgentContextResult<Vec<ContextEventSequence>> {
        let mut candidate = self.clone();
        let events = events.into_iter().collect::<Vec<_>>();
        let groups = events
            .iter()
            .filter_map(|event| event.execution_group_id.clone())
            .collect::<BTreeSet<_>>();
        let sequences = candidate
            .context
            .append_conversation_events(events)
            .map_err(|_| {
                AgentContextError::new("replay execution admission failed canonical validation")
            })?;
        for group in &groups {
            candidate.context.retain_pending_execution_group(group)?;
            candidate.source_lifecycle.closed_groups.remove(group);
        }
        candidate.record_arrivals(&sequences)?;
        for group in &groups {
            candidate.refresh_accounting_group(group)?;
        }
        candidate.validate_membership()?;
        *self = candidate;
        Ok(sequences)
    }

    /// Captures an exact pending group's admitted source frontier. The caller
    /// supplies the occurrence from its actual append/restore receipt, not a
    /// guessed latest generation. The handle also binds the current protection
    /// allocation. This fence is not execution/reap evidence.
    pub fn capture_execution_owner(
        &self,
        group: &ContextExecutionGroupId,
        frontier: ContextEventSequence,
    ) -> AgentContextResult<ReplayExecutionOwner> {
        if !self.context.execution_group_is_pending(group)
            || self.group_frontier(group) != Some(frontier)
        {
            return Err(AgentContextError::new(
                "execution owner does not match pending source frontier",
            ));
        }
        Ok(ReplayExecutionOwner {
            owner_identity: self.owner_identity.clone(),
            protection: self
                .context
                .pending_execution_groups
                .get(group)
                .cloned()
                .ok_or_else(|| {
                    AgentContextError::new("pending execution allocation is unavailable")
                })?,
            group: group.clone(),
            frontier,
        })
    }

    /// Releases group protection only for the captured source incarnation after
    /// runtime retirement and complete native pairing. A later append invalidates
    /// an older closure, as does renewed protection at the same frontier. This
    /// supplies no native launch/reap/worker authority.
    pub fn finish_execution_group(
        &mut self,
        owner: &ReplayExecutionOwner,
    ) -> AgentContextResult<()> {
        let stale =
            || AgentContextError::new("execution closure has a stale owner or source frontier");
        let protection = self
            .context
            .pending_execution_groups
            .get(&owner.group)
            .ok_or_else(stale)?
            .clone();
        if owner.owner_identity != self.owner_identity
            || protection != owner.protection
            || self.group_frontier(&owner.group) != Some(owner.frontier)
        {
            return Err(stale());
        }
        self.validate_native_group_closure(&owner.group)?;
        let mut candidate = self.clone();
        candidate
            .context
            .pending_execution_groups
            .remove(&owner.group);
        candidate.source_lifecycle.closed_groups.insert(
            owner.group.clone(),
            ReplayExecutionClosure {
                frontier: owner.frontier,
                protection: protection.witness(),
            },
        );
        candidate.refresh_accounting_group(&owner.group)?;
        candidate.validate_membership()?;
        *self = candidate;
        Ok(())
    }

    /// Verifies an exact already-completed controller source fence for an
    /// idempotent local retirement retry. Cold descriptive completion, a foreign
    /// incarnation, reopened source or a newer frontier cannot satisfy it.
    /// Legitimate compaction may cover the raw frontier; its original weak
    /// closure remains verifiable only while that exact allocation is held.
    /// This grants no native worker, child result or persistence acknowledgment.
    pub fn execution_group_finished(&self, owner: &ReplayExecutionOwner) -> bool {
        owner.owner_identity == self.owner_identity
            && !self.context.execution_group_is_pending(&owner.group)
            && self
                .group_frontier(&owner.group)
                .is_none_or(|frontier| frontier == owner.frontier)
            && self
                .source_lifecycle
                .closed_groups
                .get(&owner.group)
                .is_some_and(|closed| {
                    closed.frontier == owner.frontier
                        && closed.protection.matches(&owner.protection)
                })
    }

    /// Reads the last original occurrence of one group without changing it.
    fn group_frontier(&self, group: &ContextExecutionGroupId) -> Option<ContextEventSequence> {
        self.context
            .chronology()
            .iter()
            .rev()
            .find(|event| event.execution_group_id() == Some(group))
            .map(ConversationEvent::sequence)
    }

    /// Appends a settled neutral fact with a fresh original occurrence identity.
    /// Equal text remains separate source; no provider or native work is replayed.
    pub fn append_fact(
        &mut self,
        label: impl Into<String>,
        content: impl Into<String>,
    ) -> AgentContextResult<ContextEventSequence> {
        let mut candidate = self.clone();
        let sequence = candidate
            .context
            .append_runtime_fact_event(label, content)
            .map_err(|_| {
                AgentContextError::new("replay fact admission failed canonical validation")
            })?;
        candidate.record_arrivals(&[sequence])?;
        candidate.validate_membership()?;
        *self = candidate;
        Ok(sequence)
    }
}

/// Lists instruction families whose explicit task owner may retire their exact
/// chronology retention. Stable authority and arbitrary runtime policy cannot
/// acquire this lifecycle merely through a label or a completion request.
pub(super) fn instruction_source_can_complete(block: &ContextBlock) -> bool {
    block.placement == ContextPlacement::ConversationAppend
        && matches!(
            block.source,
            ContextSourceKind::UserInstruction
                | ContextSourceKind::SkillInstruction
                | ContextSourceKind::PersistedContextDocument
                | ContextSourceKind::LocalMessage
        )
}

/// Typed neutral references remain exact even when they share a source family
/// with task instructions. Lifecycle selection must use the event's committed
/// semantics rather than re-infer them from its read-only block projection.
pub(super) fn instruction_event_can_complete(event: &ConversationEvent) -> bool {
    instruction_source_can_complete(event.block())
        && matches!(
            event.semantic_kind(),
            super::ContextSemanticKind::UserEvent | super::ContextSemanticKind::TaskPrelude
        )
}

impl std::fmt::Debug for ReplayEpochContext {
    /// Emits controller identities and counts without prompt or source content.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReplayEpochContext")
            .field("conversation", &self.conversation)
            .field("revision", &self.revision)
            .field("policy", &self.policy)
            .field("head", &self.head)
            .field("raw_members", &self.members.len())
            .field("active_instruction_owners", &self.instruction_owners.len())
            .finish_non_exhaustive()
    }
}
