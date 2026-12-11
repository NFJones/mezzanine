//! Process-free blocking execution with bounded actor authority requests.
//!
//! The root service must retain a producer before polling claim and keep it
//! through actual join and original canonical/durable settlement. This bridge
//! supplies current preparation scopes and short endpoint leases over the actor
//! channel; it never runs actor state inside a blocking worker or renews the
//! original action budget. Dropped RPC replies cannot lose claimed dispatch or
//! authorize replay. Raw outcome custody acknowledgement is not durable transfer.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mez_agent::native_action::{
    NativeCommitIdentity, NativeEffectCertainty, NativePatchOutcome, NativePatchPhase,
};
use mez_agent::permissions::PathScopes;

use super::AsyncRuntimeSessionHandle;
use crate::error::{MezError, Result};
use crate::runtime::native_filesystem::NativePatchCommitFence;
use crate::runtime::native_filesystem::{
    NativeFilesystemArchiveObservation, NativeFilesystemProducer,
};
use crate::runtime::native_filesystem::{NativeFilesystemAttempt, RuntimeNativeFilesystemDispatch};
use crate::runtime::native_filesystem::{
    NativePatchAuthority, NativePatchWorkerOutcome, NativePatchWorkerRequest, execute_native_patch,
};
use crate::runtime::native_filesystem::{NativePatchCommitLease, NativePatchCommitProposal};

/// Claims and starts using an owner the caller already retained in its root
/// registry. Cancelling this future requires closing/retiring that same owner;
/// no reply is the sole custodian of a dispatch or producer outcome.
pub(crate) async fn claim_and_start_native_filesystem_producer(
    handle: AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<bool> {
    if !handle
        .claim_native_filesystem_producer(producer.clone())
        .await?
    {
        return Ok(false);
    }
    start_native_filesystem_producer(handle, producer).await
}

/// Observes the actual join and retains the original raw Arc in actor custody.
/// The caller must keep its producer until canonical/durable transfer succeeds;
/// this raw acknowledgement never frees either original settlement owner.
#[cfg(test)]
pub(crate) async fn retain_joined_native_filesystem_outcome(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<Arc<NativePatchWorkerOutcome>>> {
    let Some(outcome) = producer.observe().await? else {
        return Ok(None);
    };
    handle
        .retain_native_filesystem_outcome(producer.attempt().clone(), Arc::clone(&outcome))
        .await?;
    Ok(Some(outcome))
}

/// Observes original joined facts and projects their canonical/context result.
/// Root custody must remain retained: audit, publication and archive ownership
/// are separate required gates and this helper issues no settlement receipt.
#[cfg(test)]
pub(crate) async fn project_joined_native_filesystem_facts(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<Arc<NativePatchWorkerOutcome>>> {
    let Some(outcome) = producer.observe().await? else {
        return Ok(None);
    };
    use crate::runtime::native_filesystem::NativeFilesystemProjection;
    match handle
        .project_joined_filesystem_completion(producer)
        .await?
    {
        NativeFilesystemProjection::Advanced(_) => Ok(Some(outcome)),
        NativeFilesystemProjection::RetainedAuditFailure(error)
        | NativeFilesystemProjection::RetainedHookDiagnosticRefusal(error)
        | NativeFilesystemProjection::RetainedArchiveAppendRefusal(error) => Err(error),
    }
}

/// Joins and projects original facts, then observes actual checked archive
/// admission. Pending returns None while both original owners remain retained;
/// acceptance alone never permits root-service producer removal or replay.
#[cfg(test)]
pub(crate) async fn prepare_joined_native_filesystem_archive(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance>> {
    if project_joined_native_filesystem_facts(handle, producer)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    checked_projected_filesystem_archive(handle, producer).await
}

#[cfg(test)]
async fn checked_projected_filesystem_archive(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance>> {
    let Some(acceptance) = handle
        .prepare_native_filesystem_archive(producer.attempt().clone())
        .await?
    else {
        return Ok(None);
    };
    if !handle
        .validate_native_filesystem_archive(acceptance.clone())
        .await?
    {
        return Ok(None);
    }
    Ok(Some(acceptance))
}

/// Completes exact source/actual-producer handoff without replay. The root
/// removes only this acknowledged allocation, using acknowledges before removal.
/// Cached committed evidence survives reply loss and later group changes.
#[cfg(test)]
pub(crate) async fn transfer_joined_native_filesystem_producer(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemTransfer>> {
    match observe_joined_filesystem_settlement(handle, producer).await? {
        JoinedFilesystemSettlement::Pending => Ok(None),
        JoinedFilesystemSettlement::Transferred(transfer) => Ok(Some(transfer)),
        JoinedFilesystemSettlement::RetainedAuditFailure(error)
        | JoinedFilesystemSettlement::RetainedHookDiagnosticRefusal(error)
        | JoinedFilesystemSettlement::RetainedArchiveAppendRefusal(error)
        | JoinedFilesystemSettlement::RetainedArchivePrefixMismatch(error) => Err(error),
    }
}

/// A negative result keeps the original producer and every archive obligation
/// owned. It cannot be used as an acknowledgment.
pub(crate) enum JoinedFilesystemSettlement {
    Pending,
    Transferred(crate::runtime::native_filesystem::NativeFilesystemTransfer),
    RetainedAuditFailure(MezError),
    RetainedHookDiagnosticRefusal(MezError),
    RetainedArchiveAppendRefusal(MezError),
    RetainedArchivePrefixMismatch(MezError),
}

/// Observes the exact joined producer and advances only its original gates.
/// Transport and unqualified settlement errors remain outside the disposition.
pub(crate) async fn observe_joined_filesystem_settlement(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<JoinedFilesystemSettlement> {
    use crate::runtime::native_filesystem::NativeFilesystemProjection;
    use JoinedFilesystemSettlement::{Pending, RetainedAuditFailure, Transferred};
    if let Some(accepted) = producer.transfer_acknowledgement()? {
        return Ok(if accepted.acknowledges(producer) {
            Transferred(accepted)
        } else {
            Pending
        });
    }
    if let Some(error) = observe_original_archive_error(handle, producer).await? {
        return Ok(JoinedFilesystemSettlement::RetainedArchivePrefixMismatch(
            error,
        ));
    }
    if producer.observe().await?.is_none() {
        return Ok(Pending);
    }
    let source = match handle.prepare_joined_filesystem_archive(producer).await? {
        NativeFilesystemProjection::Advanced(Some(source)) => source,
        NativeFilesystemProjection::Advanced(None) => return Ok(Pending),
        NativeFilesystemProjection::RetainedAuditFailure(error) => {
            return Ok(RetainedAuditFailure(error));
        }
        NativeFilesystemProjection::RetainedHookDiagnosticRefusal(error) => {
            return Ok(JoinedFilesystemSettlement::RetainedHookDiagnosticRefusal(
                error,
            ));
        }
        NativeFilesystemProjection::RetainedArchiveAppendRefusal(error) => {
            return Ok(JoinedFilesystemSettlement::RetainedArchiveAppendRefusal(
                error,
            ));
        }
    };
    if !handle
        .validate_native_filesystem_archive(source.clone())
        .await?
    {
        return Ok(Pending);
    }
    let storage = match seal_prepared_native_filesystem_archive(handle, producer, source).await? {
        NativeFilesystemArchiveObservation::Pending => return Ok(Pending),
        NativeFilesystemArchiveObservation::Settled(storage) => storage,
        NativeFilesystemArchiveObservation::RetainedPrefixMismatch(error) => {
            return Ok(JoinedFilesystemSettlement::RetainedArchivePrefixMismatch(
                error,
            ));
        }
    };
    let Some(accepted) = handle
        .transfer_native_filesystem_producer(producer.clone(), storage)
        .await?
    else {
        return Ok(Pending);
    };
    Ok(if accepted.acknowledges(producer) {
        Transferred(accepted)
    } else {
        Pending
    })
}

/// Observes original archive workers before any source replacement, registers
/// new work in root custody before its first poll, and asks the actor to accept
/// only genuine joined storage evidence. A Waiting read may be explicitly
/// rechecked; this never appends or recovers a mutation or releases a producer.
#[cfg(test)]
pub(crate) async fn seal_joined_native_filesystem_archive(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement>> {
    if let Some(error) = observe_original_archive_error(handle, producer).await? {
        return Err(error);
    }
    let Some(source) = prepare_joined_native_filesystem_archive(handle, producer).await? else {
        return Ok(None);
    };
    seal_prepared_native_filesystem_archive(handle, producer, source)
        .await?
        .into_settlement()
}

/// Returns a local failure only when the actor retained the exact mismatch.
async fn observe_original_archive_error(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<MezError>> {
    if let Some((source, receipt)) = producer.archive_worker()?
        && let Err(error) = receipt.observe().await
    {
        return match handle
            .classify_native_filesystem_archive_storage(source)
            .await?
        {
            NativeFilesystemArchiveObservation::RetainedPrefixMismatch(original) => {
                Ok(Some(original))
            }
            _ => Err(error),
        };
    }
    Ok(None)
}

/// Uses the same actual storage-worker owner for joined and refused sources.
/// Source provenance is established separately; no semantic empty result can
/// substitute for checked original physical prefix/no-save acceptance.
async fn seal_prepared_native_filesystem_archive(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
    source: crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance,
) -> Result<NativeFilesystemArchiveObservation> {
    use NativeFilesystemArchiveObservation::{Pending, RetainedPrefixMismatch, Settled};
    let worker_error = match producer.register_archive_worker(&source)? {
        Some(receipt) => receipt.recheck().await.err(),
        None => None,
    };
    let observation = handle
        .classify_native_filesystem_archive_storage(source)
        .await?;
    match (observation, worker_error) {
        (retained @ RetainedPrefixMismatch(_), _) => Ok(retained),
        (_, Some(error)) => Err(error),
        (Pending, None) => Ok(Pending),
        (Settled(settlement), None) => {
            if handle
                .validate_native_filesystem_archive_settlement(settlement.clone())
                .await?
            {
                Ok(Settled(settlement))
            } else {
                Ok(Pending)
            }
        }
    }
}

/// Settles positive original no-dispatch source without observing a fake worker
/// join. Actual canonical/context/required storage gates remain independently
/// enforced and lost replies recover the same historical refusal acknowledgement.
pub(crate) async fn transfer_refused_native_filesystem_producer(
    handle: &AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemRefusalTransfer>> {
    if let Some(accepted) = producer.refusal_acknowledgement()? {
        return Ok(accepted.acknowledges(producer).then_some(accepted));
    }
    if let Some(error) = observe_original_archive_error(handle, producer).await? {
        return Err(error);
    }
    if handle
        .refuse_native_filesystem_producer(producer.clone())
        .await?
        .is_none()
    {
        return Ok(None);
    }
    handle
        .project_native_filesystem_completion(producer.attempt().clone())
        .await?;
    let Some(source) = handle
        .prepare_native_filesystem_archive(producer.attempt().clone())
        .await?
    else {
        return Ok(None);
    };
    if !handle
        .validate_native_filesystem_archive(source.clone())
        .await?
    {
        return Ok(None);
    }
    let Some(storage) = seal_prepared_native_filesystem_archive(handle, producer, source)
        .await?
        .into_settlement()?
    else {
        return Ok(None);
    };
    let accepted = handle
        .transfer_refused_native_filesystem_producer(producer.clone(), storage)
        .await?;
    Ok(accepted.filter(|ack| ack.acknowledges(producer)))
}

/// Starts a claimed producer once, retaining its actual blocking handle first.
/// No subprocess, shell adapter, environment discovery or PTY input is used.
pub(crate) async fn start_native_filesystem_producer(
    handle: AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
) -> Result<bool> {
    let runtime = tokio::runtime::Handle::current();
    let progress_owner = producer.progress_recorder();
    producer
        .start(move |dispatch| execute(dispatch, handle, runtime, progress_owner, || {}))
        .await
}

/// Executes actual descriptor work with the original admitted action budget.
fn execute(
    dispatch: RuntimeNativeFilesystemDispatch,
    handle: AsyncRuntimeSessionHandle,
    runtime: tokio::runtime::Handle,
    progress_owner: crate::runtime::native_filesystem::NativeFilesystemProgressRecorder,
    mut after_endpoint: impl FnMut(),
) -> NativePatchWorkerOutcome {
    let identity = Arc::new(dispatch.work.identity.clone());
    let root = match dispatch
        .fence
        .check()
        .and_then(|()| dispatch.work.source.capture_root())
    {
        Ok(root) => root,
        Err(error) => {
            return NativePatchWorkerOutcome {
                result: NativePatchOutcome {
                    identity: (*identity).clone(),
                    phase: NativePatchPhase::Snapshot,
                    certainty: NativeEffectCertainty::Unexecuted,
                    confirmed_effects: Vec::new(),
                    diagnostic: Some(error.message().chars().take(8192).collect()),
                },
                receipts: Vec::new(),
                completed_operations: Vec::new(),
            };
        }
    };
    let request = NativePatchWorkerRequest {
        identity: (*identity).clone(),
        root,
        scopes: dispatch.scopes,
        fence: dispatch.fence.clone(),
    };
    let progress_handle = handle.clone();
    let authority = ActorAuthority {
        handle,
        runtime,
        attempt: dispatch.attempt,
        identity,
        fence: dispatch.fence,
    };
    execute_native_patch(request, authority, |receipt| {
        if let Ok(Some(delivery)) = progress_owner.record_confirmed_progress(receipt) {
            progress_handle.try_native_filesystem_progress(delivery);
        }
        after_endpoint();
    })
}

/// Executes the genuine descriptor/RPC path through a
/// test-only boundary. It cannot invent a confirmed endpoint or override authority.
#[cfg(test)]
pub(crate) fn execute_for_tests(
    dispatch: RuntimeNativeFilesystemDispatch,
    handle: AsyncRuntimeSessionHandle,
    runtime: tokio::runtime::Handle,
    progress_owner: crate::runtime::native_filesystem::NativeFilesystemProgressRecorder,
) -> NativePatchWorkerOutcome {
    execute(dispatch, handle, runtime, progress_owner, || {})
}

/// Injects a fixture fault only after a real endpoint receipt is recorded.
#[cfg(all(test, target_os = "linux"))]
pub(crate) async fn start_native_filesystem_producer_with_endpoint_fault_for_tests(
    handle: AsyncRuntimeSessionHandle,
    producer: &NativeFilesystemProducer,
    panic_after_endpoint: bool,
) -> Result<bool> {
    let runtime = tokio::runtime::Handle::current();
    let recorder = producer.progress_recorder();
    producer
        .start(move |dispatch| {
            let fence = dispatch.fence.clone();
            let mut endpoint_committed = false;
            let outcome = execute(dispatch, handle, runtime, recorder, || {
                endpoint_committed = true;
                fence.cancel();
            });
            // Panic outside the descriptor executor's unwind boundary. The
            // producer must recover the recorded endpoint, not this outcome.
            assert!(
                !panic_after_endpoint || !endpoint_committed,
                "injected filesystem worker panic after endpoint commit"
            );
            outcome
        })
        .await
}

/// Blocking-side authority client; concrete mutations still need actor leases.
struct ActorAuthority {
    /// Original serialized actor destination retained by the request owner.
    handle: AsyncRuntimeSessionHandle,
    /// Owning runtime used only from its blocking task context.
    runtime: tokio::runtime::Handle,
    /// Exact admitted attempt, never reconstructed labels.
    attempt: NativeFilesystemAttempt,
    /// Immutable full semantic identity shared across actor requests.
    identity: Arc<NativeCommitIdentity>,
    /// Exact finite action deadline and cooperative cancellation owner.
    fence: NativePatchCommitFence,
}

impl ActorAuthority {
    /// Waits within the remaining original budget and polls cancellation while
    /// queued. Dropping the RPC releases any undelivered lease without replay.
    fn request<T>(
        &self,
        identity: &NativeCommitIdentity,
        request: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if identity != self.identity.as_ref() {
            return Err(MezError::conflict(
                "native filesystem RPC semantic identity changed",
            ));
        }
        let remaining = self.fence.remaining()?;
        self.runtime.block_on(async {
            tokio::pin!(request);
            let deadline = tokio::time::sleep(remaining);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    result = &mut request => {
                        self.fence.check()?;
                        return result;
                    }
                    _ = &mut deadline => return Err(MezError::conflict("native filesystem actor request deadline elapsed")),
                    _ = tokio::time::sleep(Duration::from_millis(10)) => self.fence.check()?,
                }
            }
        })
    }
}

impl NativePatchAuthority for ActorAuthority {
    /// Obtains bounded typed preparation authority for original touched paths.
    fn scopes(
        &mut self,
        identity: &NativeCommitIdentity,
        phase: NativePatchPhase,
        path: &str,
    ) -> Result<PathScopes> {
        if path.len() > 4096 {
            return Err(MezError::invalid_args(
                "native filesystem RPC path budget exceeded",
            ));
        }
        self.request(
            identity,
            self.handle.native_filesystem_scopes(
                self.attempt.clone(),
                Arc::clone(&self.identity),
                phase,
                path.to_owned(),
            ),
        )
    }

    /// Obtains one exact actor-issued endpoint lease, never a scope-only grant.
    fn commit(
        &mut self,
        identity: &NativeCommitIdentity,
        proposal: &NativePatchCommitProposal,
    ) -> Result<NativePatchCommitLease> {
        self.request(
            identity,
            self.handle.native_filesystem_commit(
                self.attempt.clone(),
                Arc::clone(&self.identity),
                Arc::new(proposal.clone()),
            ),
        )
    }
}
