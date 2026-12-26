//! Physical receipt ordering for a bounded cohort of ordinary append owners.
//!
//! Workers still join through the actor's receipt custody. This frontier only
//! decides which existing jobs can enter the blocking pool concurrently; it
//! grants no receipt, path, replay, or completion authority.

use crate::runtime::RuntimeSideEffect;
use crate::storage::transcript::AgentTranscriptStore;
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};

pub(in crate::host::async_runtime) const MAX_OWNERS: usize = 4;
/// Each retained selection pins three descriptors until the original claim settles.
pub(super) const MAX_LIVE_RECEIPTS: usize = 64;
const MAX_PARALLEL_ROWS: usize = 128;
const MAX_PARALLEL_SOURCE_BYTES: usize = 1024 * 1024;

/// A conservative grouping key. Independently opened stores and any pair of
/// names that may alias on a case-insensitive volume do not run concurrently.
/// Actual lock, RAW and placement selection remains the store's responsibility.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct OrdinaryOwner {
    store: AgentTranscriptStore,
    folded_conversation: String,
}

impl OrdinaryOwner {
    fn from_receipts(receipts: &[(u64, RuntimeSideEffect)]) -> Option<Self> {
        // Bound classification by the descriptor budget, not worker count.
        if receipts.len() > MAX_LIVE_RECEIPTS {
            return None;
        }
        let ((_, first), rest) = receipts.split_first()?;
        let owner = Self::from_effect(first)?;
        rest.iter()
            .all(|(_, effect)| Self::from_effect(effect).is_some_and(|next| owner.same_lane(&next)))
            .then_some(owner)
    }

    /// Classifies a small ordinary append for logical scheduling only.
    pub(in crate::host::async_runtime) fn from_effect(effect: &RuntimeSideEffect) -> Option<Self> {
        let RuntimeSideEffect::PersistTranscriptEntries { batch, .. } = effect else {
            return None;
        };
        if batch.entries().len() > MAX_PARALLEL_ROWS {
            return None;
        }
        let mut remaining = MAX_PARALLEL_SOURCE_BYTES;
        for row in batch.entries() {
            for field in [
                &row.conversation_id,
                &row.turn_id,
                &row.agent_id,
                &row.pane_id,
                &row.content,
            ] {
                remaining = remaining.checked_sub(field.len())?;
            }
        }
        Self::serial_destination(effect)
    }

    /// Qualifies an append destination without imposing lateral work limits.
    pub(super) fn serial_destination(effect: &RuntimeSideEffect) -> Option<Self> {
        let (store, path, batch) = match effect {
            RuntimeSideEffect::PersistTranscriptEntries { store, path, batch }
                if batch.row_accounting().is_some() && !batch.has_initial_authority() =>
            {
                (store, path, batch)
            }
            RuntimeSideEffect::PersistInitialTranscript { store, path, batch }
                if batch.has_initial_authority() =>
            {
                (store, path, batch)
            }
            _ => return None,
        };
        if store.conversation_uses_shared_namespace(batch.conversation_id())
            || store.transcript_path(batch.conversation_id()).ok().as_ref() != Some(path)
        {
            return None;
        }
        Some(Self {
            store: store.clone(),
            folded_conversation: batch.conversation_id().to_ascii_lowercase(),
        })
    }

    pub(super) fn same_store(&self, other: &Self) -> bool {
        self.store.shares_handle_identity(&other.store)
    }

    pub(super) fn same_conversation_name(&self, other: &Self) -> bool {
        self.folded_conversation == other.folded_conversation
    }

    pub(super) fn folded_conversation(&self) -> &str {
        &self.folded_conversation
    }

    /// The actor has already authenticated this exact refused proposal.
    /// Parallel work limits do not limit its ordering or retention fence.
    pub(super) fn refused(effect: &RuntimeSideEffect) -> Option<Self> {
        let (store, batch) = match effect {
            RuntimeSideEffect::PersistTranscriptEntries { store, batch, .. }
            | RuntimeSideEffect::PersistInitialTranscript { store, batch, .. } => (store, batch),
            _ => return None,
        };
        Some(Self {
            store: store.clone(),
            folded_conversation: batch.conversation_id().to_ascii_lowercase(),
        })
    }

    pub(super) fn uses_store(&self, store: &AgentTranscriptStore) -> bool {
        self.store.shares_handle_identity(store)
    }

    pub(super) fn same_lane(&self, other: &Self) -> bool {
        self.same_conversation_name(other) && self.same_store(other)
    }
}

/// Only split a bounded cohort with no mixed store, initial projection, or
/// oversized append. Same-lane dependencies still chain in enqueue order.
pub(super) fn can_split_receipt_group(receipts: &[(u64, RuntimeSideEffect)]) -> bool {
    if !(2..=MAX_LIVE_RECEIPTS).contains(&receipts.len()) {
        return false;
    }
    let mut owners = receipts
        .iter()
        .map(|(_, effect)| OrdinaryOwner::from_effect(effect));
    let Some(Some(first)) = owners.next() else {
        return false;
    };
    let mut has_independent_owner = false;
    owners.all(|owner| {
        owner.is_some_and(|owner| {
            has_independent_owner |= !first.same_conversation_name(&owner);
            first.same_store(&owner)
        })
    }) && has_independent_owner
}

/// Tracks only the latest physical completion in each dependency chain.
/// A saturated blocking pool does not create a logical dependency. Only
/// ready workers queue for a permit, in the semaphore's FIFO order.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct ReceiptFrontier {
    barrier: Option<watch::Receiver<bool>>,
    lanes: Vec<(OrdinaryOwner, watch::Receiver<bool>)>,
    workers: Arc<Semaphore>,
}

impl Default for ReceiptFrontier {
    fn default() -> Self {
        Self {
            barrier: None,
            lanes: Vec::new(),
            workers: Arc::new(Semaphore::new(MAX_OWNERS)),
        }
    }
}

impl ReceiptFrontier {
    pub(super) fn worker_slots(&self) -> Arc<Semaphore> {
        Arc::clone(&self.workers)
    }

    /// Returns exact predecessors and a completion signal to retain until join.
    pub(super) fn admit(
        &mut self,
        receipts: &[(u64, RuntimeSideEffect)],
    ) -> (Vec<watch::Receiver<bool>>, watch::Sender<bool>) {
        self.lanes.retain(|(_, finished)| !*finished.borrow());
        if self.barrier.as_ref().is_some_and(|done| *done.borrow()) {
            self.barrier = None;
        }
        let (finished, completion) = watch::channel(false);
        let mut predecessors = self.barrier.iter().cloned().collect::<Vec<_>>();
        if let Some(owner) = OrdinaryOwner::from_receipts(receipts)
            && self.lanes.iter().all(|(old, _)| old.same_store(&owner))
        {
            if let Some((_, previous)) =
                self.lanes.iter_mut().find(|(old, _)| old.same_lane(&owner))
            {
                predecessors.push(std::mem::replace(previous, completion));
                return (predecessors, finished);
            }
            self.lanes.push((owner, completion));
            return (predecessors, finished);
        }
        predecessors.extend(self.lanes.drain(..).map(|(_, previous)| previous));
        self.barrier = Some(completion);
        (predecessors, finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    #[test]
    fn saturation_adds_no_logical_fence_but_shared_work_still_joins_all_lanes() {
        let store = AgentTranscriptStore::new(std::env::temp_dir());
        let receipt = |id, conversation: &str| {
            [(
                id,
                RuntimeSideEffect::PersistTranscriptEntries {
                    store: store.clone(),
                    path: store.transcript_path(conversation).unwrap(),
                    batch: TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
                        conversation_id: conversation.into(),
                        sequence: 1,
                        created_at_unix_seconds: 1,
                        role: TranscriptRole::User,
                        turn_id: "turn-1".into(),
                        agent_id: "agent-%1".into(),
                        pane_id: "%1".into(),
                        content: "generated receipt".into(),
                    }])
                    .unwrap(),
                },
            )]
        };
        for reserved in ["ArChIvEd", "active-agent-sessions", "ACTIVE-AGENT-SESSIONS"] {
            assert!(OrdinaryOwner::from_receipts(&receipt(99, reserved)).is_none());
        }
        let mut frontier = ReceiptFrontier::default();
        let mut incumbents = Vec::new();
        for i in 0..MAX_OWNERS {
            let (waits, done) = frontier.admit(&receipt(i as u64 + 1, &format!("owner-{i}")));
            assert!(waits.is_empty());
            incumbents.push(done);
        }
        let (alias, alias_done) = frontier.admit(&receipt(100, "OWNER-0"));
        assert_eq!(alias.len(), 1);
        assert!(alias[0].same_channel(&incumbents[0].subscribe()));

        let (overflow, overflow_done) = frontier.admit(&receipt(101, "overflow"));
        assert!(overflow.is_empty());
        let (later, later_done) = frontier.admit(&receipt(102, "owner-1"));
        assert_eq!(later.len(), 1);
        assert!(later[0].same_channel(&incumbents[1].subscribe()));

        let (shared, shared_done) = frontier.admit(&receipt(103, "archived"));
        assert_eq!(shared.len(), MAX_OWNERS + 1);
        assert!(
            shared
                .iter()
                .any(|lane| lane.same_channel(&alias_done.subscribe()))
        );
        assert!(
            shared
                .iter()
                .any(|lane| lane.same_channel(&overflow_done.subscribe()))
        );
        assert!(
            shared
                .iter()
                .any(|lane| lane.same_channel(&later_done.subscribe()))
        );
        let (after_shared, _) = frontier.admit(&receipt(104, "after-shared"));
        assert_eq!(after_shared.len(), 1);
        assert!(after_shared[0].same_channel(&shared_done.subscribe()));

        incumbents[1].send_replace(true);
        assert!(*later[0].borrow());
        assert!(!*alias[0].borrow());
        alias_done.send_replace(true);
        overflow_done.send_replace(true);
        assert!(!*after_shared[0].borrow());
    }
}
