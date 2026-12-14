//! Actor custody for the original required-audit reload and its physical append.

use super::{AsyncRuntimeRequest, AsyncRuntimeSessionActor, RuntimeSnapshotControlAsyncOutcome};
use crate::error::MezError;
use crate::runtime::StagedAuditRestore;
use crate::security::audit::{AuditAppendReceipt, AuditAppendWork};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Notify;

/// The ordered writer owns this observation through actual batch execution.
/// Drop wakes the actor only after releasing the writer's evidence reference.
pub(in crate::host::async_runtime) struct AuditBatchObservation {
    finished: Option<Arc<AtomicBool>>,
    wake: Arc<Notify>,
}

impl AuditBatchObservation {
    pub(in crate::host::async_runtime) fn new(wake: Arc<Notify>) -> Self {
        Self {
            finished: Some(Arc::new(AtomicBool::new(false))),
            wake,
        }
    }

    pub(in crate::host::async_runtime) fn witness(&self) -> Arc<AtomicBool> {
        self.finished
            .as_ref()
            .expect("live batch observation")
            .clone()
    }

    pub(in crate::host::async_runtime) fn finish(&self) {
        self.finished
            .as_ref()
            .expect("live batch observation")
            .store(true, Ordering::Release);
    }
}

impl Drop for AuditBatchObservation {
    fn drop(&mut self) {
        if let Some(finished) = self.finished.take()
            && !finished.load(Ordering::Acquire)
        {
            drop(finished);
            self.wake.notify_one();
        }
    }
}

pub(in crate::host::async_runtime) struct PendingAuditRestore {
    pub(super) staged: StagedAuditRestore,
    pub(super) append: AuditAppendWork,
    pub(super) continuation: AsyncRuntimeRequest,
}

impl std::fmt::Debug for PendingAuditRestore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAuditRestore")
            .field("receipt", self.staged.receipt())
            .finish_non_exhaustive()
    }
}

impl AsyncRuntimeSessionActor {
    pub(super) fn audit_restore_receipt(&self) -> Option<AuditAppendReceipt> {
        self.audit_restore
            .as_ref()
            .map(|pending| pending.staged.receipt().clone())
    }

    pub(super) fn poll_audit_restore(&mut self) -> Option<AsyncRuntimeRequest> {
        // While this fence is unresolved the router cannot have offered the
        // restoration. Refusing it does not retire or replay the older batch.
        if self.side_effect_routes.audit_predecessor_unproven() {
            return self.finish_audit_restore(Err(MezError::invalid_state(
                "an earlier audit write has no proven outcome; restoration refused",
            )));
        }
        if !self
            .audit_restore
            .as_ref()?
            .staged
            .receipt()
            .worker_joined()
        {
            return None;
        }
        self.finish_audit_restore(Ok(()))
    }

    fn finish_audit_restore(
        &mut self,
        disposition: crate::error::Result<()>,
    ) -> Option<AsyncRuntimeRequest> {
        let PendingAuditRestore {
            staged,
            mut continuation,
            ..
        } = *self.audit_restore.take()?;
        self.side_effect_routes.remove_audit_restore();
        let AsyncRuntimeRequest::CompleteSnapshotControlInput {
            work,
            outcome,
            reply,
            ..
        } = &mut continuation
        else {
            unreachable!("audit restoration retains a reload continuation");
        };
        let RuntimeSnapshotControlAsyncOutcome::ConfigReload(Ok(prepared)) = std::mem::replace(
            outcome.as_mut(),
            RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(String::new()),
        ) else {
            unreachable!("audit restoration retains the original candidate");
        };
        let disposition = disposition.and_then(|()| {
            if reply.is_closed() || self.message_custody_shutdown_pending() {
                Err(MezError::conflict(
                    "audit restoration caller or runtime has closed",
                ))
            } else {
                Ok(())
            }
        });
        let body =
            self.service
                .complete_required_audit_restore(work, prepared, staged, disposition);
        **outcome = RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(body);
        Some(continuation)
    }

    pub(super) async fn retire_pending_audit_restore(&mut self) {
        let Some(pending) = &self.audit_restore else {
            return;
        };
        let error = pending
            .append
            .retire_audit_restore()
            .await
            .err()
            .unwrap_or_else(|| {
                MezError::conflict("runtime stopped before audit restoration could be installed")
            });
        if let Some(AsyncRuntimeRequest::CompleteSnapshotControlInput { reply, .. }) =
            self.finish_audit_restore(Err(error.clone()))
        {
            let _ = reply.send(Err(error));
        }
    }
}
