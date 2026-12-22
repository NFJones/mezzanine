//! Actor custody for the original required-audit reload and its physical append.

use super::{AsyncRuntimeRequest, AsyncRuntimeSessionActor, RuntimeSnapshotControlAsyncOutcome};
use crate::error::MezError;
use crate::runtime::{ProjectedConfigReload, StagedAuditRestore};
use crate::security::audit::{AuditAppendReceipt, AuditAppendWork};
use std::collections::VecDeque;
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
    pub(super) staged: AuditReloadSettlement,
    pub(super) appends: VecDeque<(AuditAppendReceipt, AuditAppendWork)>,
    pub(super) continuation: AsyncRuntimeRequest,
}

pub(super) enum AuditReloadSettlement {
    Restore(StagedAuditRestore),
    Publish(Box<ProjectedConfigReload>),
}

impl std::fmt::Debug for PendingAuditRestore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAuditRestore")
            .field("pending_appends", &self.appends.len())
            .finish_non_exhaustive()
    }
}

impl AsyncRuntimeSessionActor {
    pub(super) fn audit_restore_receipt(&self) -> Option<AuditAppendReceipt> {
        self.audit_restore
            .as_ref()
            .and_then(|pending| pending.appends.front())
            .map(|(receipt, _)| receipt.clone())
    }

    pub(super) fn poll_audit_restore(&mut self) -> Option<AsyncRuntimeRequest> {
        // While this fence is unresolved the router cannot have offered the
        // restoration. Refusing it does not retire or replay the older batch.
        if self.side_effect_routes.audit_predecessor_unproven() {
            return self.finish_audit_restore(Err(MezError::invalid_state(
                "an earlier audit write has no proven outcome; restoration refused",
            )));
        }
        let pending = self.audit_restore.as_mut()?;
        while let Some((receipt, _)) = pending.appends.front() {
            if !receipt.worker_joined() {
                return None;
            }
            self.side_effect_routes.remove_audit_restore(receipt);
            pending.appends.pop_front();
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
            appends,
        } = *self.audit_restore.take()?;
        for (receipt, append) in appends {
            self.side_effect_routes.remove_audit_restore(&receipt);
            if let Err(error) = &disposition {
                append.fail_unstarted_delivery(error.clone());
            }
        }
        let AsyncRuntimeRequest::CompleteSnapshotControlInput {
            work,
            outcome,
            reply,
            caller_lifetime,
            ..
        } = &mut continuation
        else {
            unreachable!("audit restoration retains a reload continuation");
        };
        let disposition = disposition.and_then(|()| {
            if reply.is_closed()
                || caller_lifetime
                    .as_ref()
                    .is_some_and(|lifetime| lifetime.has_changed().is_err())
                || self.message_custody_shutdown_pending()
            {
                Err(MezError::conflict(
                    "audit restoration caller or runtime has closed",
                ))
            } else {
                Ok(())
            }
        });
        let body = match staged {
            AuditReloadSettlement::Restore(staged) => {
                let RuntimeSnapshotControlAsyncOutcome::ConfigReload(Ok(prepared)) =
                    std::mem::replace(
                        outcome.as_mut(),
                        RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(String::new()),
                    )
                else {
                    unreachable!("audit restoration retains the original candidate");
                };
                self.service
                    .complete_required_audit_restore(work, prepared, staged, disposition)
            }
            AuditReloadSettlement::Publish(projected) => self
                .service
                .finish_projected_config_reload(work, *projected, disposition),
        };
        **outcome = RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(body);
        Some(continuation)
    }

    pub(super) async fn retire_pending_audit_restore(&mut self) {
        let Some(pending) = &self.audit_restore else {
            return;
        };
        let mut physical_error = None;
        for (_, append) in &pending.appends {
            if let Err(error) = append.retire_audit_restore().await {
                physical_error.get_or_insert(error);
            }
        }
        let error = physical_error.unwrap_or_else(|| {
            MezError::conflict("runtime stopped before audit restoration could be installed")
        });
        if let Some(AsyncRuntimeRequest::CompleteSnapshotControlInput { reply, .. }) =
            self.finish_audit_restore(Err(error.clone()))
        {
            let _ = reply.send(Err(error));
        }
    }
}
