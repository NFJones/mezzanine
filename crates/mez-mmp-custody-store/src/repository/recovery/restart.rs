//! Reconcile at most one unpublished allocator tail before strict recovery.
//! Only the owned startup worker invokes this, never a live send or a generic
//! snapshot importer. Each write advances the retained position exactly once.

use super::*;
use crate::repository::{acceptance::AcceptancePlan, inventory::PendingCustodyRef};
use mez_agent::messaging::{MessageService, MessageStorageLimits, MessageStorageScope};

/// Retained outside the worker. A lost result permits one exact postimage,
/// never an arbitrary newer generation, even when the owner label matches.
pub struct RestartPosition {
    anchor: AcceptancePlan,
    intent: Option<CleanupImage>,
}

#[derive(PartialEq, Eq)]
struct CleanupImage {
    batch: Vec<u8>,
    watermark: u64,
    rows: [u8; 32],
}

impl CleanupImage {
    fn capture(
        store: &MmpCustodyStore,
        tx: &rusqlite::Transaction<'_>,
        generation: u64,
    ) -> Result<Self> {
        let state = store.checked_state(tx)?;
        if u64::try_from(state.generation).ok() != Some(generation)
            || !state.watermark_origin_trusted
        {
            return Err(invalid("restart transaction changed"));
        }
        Ok(Self {
            batch: state.batch,
            watermark: state.watermark,
            rows: integrity::unaffected_rows_digest(tx, &[])?,
        })
    }
}

impl RestartPosition {
    /// Freeze the first position before the first recovery attempt.
    pub fn new(anchor: AcceptancePlan) -> Self {
        Self {
            anchor,
            intent: None,
        }
    }

    pub fn anchor(&self) -> &AcceptancePlan {
        &self.anchor
    }

    /// Capture only after all transaction postconditions, immediately before commit.
    pub(crate) fn stage(
        &mut self,
        store: &MmpCustodyStore,
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<()> {
        self.intent = Some(CleanupImage::capture(
            store,
            tx,
            self.anchor.generation() + 1,
        )?);
        Ok(())
    }

    fn advance(&mut self) {
        self.anchor = self.anchor.at_generation(self.anchor.generation() + 1);
        self.intent = None;
    }

    /// Called only after the previous physical worker joined. No mutation is
    /// issued on this path; a mismatch keeps the original intent fenced.
    pub fn reconcile(&mut self, owned: &mut OwnedCustodyStore<'_>) -> Result<()> {
        owned.revalidate()?;
        let store = owned.store_mut();
        let current = store.acceptance_plan(0)?;
        if current.same_position(&self.anchor) {
            self.intent = None;
            return Ok(());
        }
        let expected = self
            .intent
            .as_ref()
            .ok_or_else(|| invalid("restart position changed"))?;
        let tx = store
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        if !self.anchor.matches_store(store)
            || CleanupImage::capture(store, &tx, self.anchor.generation() + 1)? != *expected
        {
            return Err(invalid("restart postimage changed"));
        }
        store.finish_transaction(tx)?;
        owned.revalidate()?;
        self.advance();
        Ok(())
    }
}

impl OwnedCustodyStore<'_> {
    /// Validate the checkpoint and committed history under the destination's
    /// reserved decoder budget. A failed step conveys no noncommit authority.
    /// A new process can resume a verified partial abort from the private store.
    pub fn reconcile_restart_tail(
        &mut self,
        checkpoint: Arc<MessageServiceSnapshot>,
        scope: &MessageStorageScope,
        policy: MessageStorageLimits,
        retention: (usize, usize),
        context: Option<&NativeRecoveryContext<'_>>,
        position: &mut RestartPosition,
    ) -> Result<()> {
        self.revalidate()?;
        // Exercise the actual destination quotas and native qualification on
        // the committed subset before allowing any irreversible tail cleanup.
        drop(self.reconstruct_common(
            checkpoint.clone(),
            scope,
            policy,
            retention.0,
            retention.1,
            (context, true),
        )?);
        let budget =
            MessageService::reserve_storage_recovery(scope, policy, retention.0, retention.1)
                .map_err(|_| invalid("restart reservation"))?;
        let _native = context
            .map(|c| budget.hold_metadata(c.origin.metadata_bytes()))
            .transpose()
            .map_err(|_| invalid("native restart reservation"))?;
        let limits = budget
            .decode_limits()
            .map_err(|_| invalid("restart decode budget"))?;
        let (base, ceiling) = budget
            .metadata_budget()
            .map_err(|_| invalid("restart metadata budget"))?;
        let mut metadata = (8 * 1024 * 1024usize)
            .checked_sub(ceiling)
            .ok_or_else(|| invalid("restart ceiling"))?;
        charge(&mut metadata, base)?;
        let mut tail = None;
        let watermark = {
            let store = self.store_mut();
            let transaction = store
                .connection
                .unchecked_transaction()
                .map_err(database_error)?;
            let evidence = store.qualify_history(
                checkpoint,
                limits,
                &transaction,
                metadata
                    .checked_sub(SCRATCH_METADATA)
                    .ok_or_else(|| invalid("restart scratch"))?,
                Some(&mut tail),
            )?;
            charge(&mut metadata, evidence.checkpoint_metadata)?;
            let inventory = &evidence.history.inventory;
            if !position.anchor.matches_store(store)
                || position.anchor.generation() != inventory.generation
            {
                return Err(invalid("restart position changed"));
            }
            store.finish_transaction(transaction)?;
            inventory.sequence_watermark
        };
        self.revalidate()?;
        let (sequence, chunks, declare) = match tail {
            None => return Ok(()),
            Some(PendingCustodyRef::Unfinished {
                sequence,
                present_chunks,
                ..
            }) => (sequence, present_chunks, true),
            Some(PendingCustodyRef::Aborting {
                sequence,
                present_chunks,
                ..
            }) => (sequence, present_chunks, false),
        };
        if sequence != watermark {
            return Err(invalid("unpublished occurrence is not the allocator tail"));
        }
        if declare {
            if self.declare_restart_at(limits, metadata, position)? != Some(sequence) {
                return Err(invalid("restart declaration changed"));
            }
            position.advance();
        }
        // The inventory bounds this loop by the actual dense chunk count.
        // Every deletion and its updated descriptor share one transaction.
        for remaining in (0..chunks).rev() {
            if self.cleanup_restart_at(limits, metadata, position)? != Some((sequence, remaining)) {
                return Err(invalid("restart cleanup changed"));
            }
            position.advance();
        }
        self.revalidate()
    }
}
