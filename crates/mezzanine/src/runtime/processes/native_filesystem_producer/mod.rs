//! Filesystem producer custody before claim and across monitor cancellation.
//!
//! The queue-owned enrollment and host root retain the same actual allocation
//! before its first actor claim poll. The producer keeps only a non-owning link
//! back to enrollment; dispatch and cached archive evidence follow that rule to
//! avoid source/producer self-custody. The actor installs dispatch here;
//! a oneshot reply carries acceptance only. Closing unclaimed admission prevents
//! a later queued claim from starting work. Actual blocking handles and immutable
//! outcomes remain owned outside monitor futures. Last-owner drop requests
//! cancellation, but is not join, canonical settlement or durable acknowledgement.
//! Runtime service retirement must keep an external owner until those gates finish.

use std::sync::{Arc, Mutex, OnceLock};

use crate::error::{MezError, Result};
use crate::runtime::agent::native_filesystem::{
    NativeFilesystemAttempt, NativeFilesystemWork, RuntimeNativeFilesystemDispatch,
};
use crate::runtime::processes::native_patch::commit::{
    NativePatchCommitFence, NativePatchFenceStatus,
};
use crate::runtime::processes::native_patch::worker::NativePatchWorkerOutcome;

mod archive;
mod budget;
mod execution;
mod progress;
mod refusal;
use execution::Execution;
pub(crate) use progress::{
    NativeFilesystemProgress, NativeFilesystemProgressRecorder, endpoint_progress,
};
pub(crate) use refusal::NativeFilesystemRefusal;

/// Short request-local admission state; no asynchronous wait holds this lock.
struct Admission {
    /// Retirement closes admission monotonically, even before an actor claim.
    closed: bool,
    /// A claim reservation is active without holding a lock across actor policy.
    claiming: bool,
    /// Original work remains available after dispatch moves to a producer.
    work: Option<Arc<NativeFilesystemWork>>,
    /// Exact action fence, retained independently of a running closure.
    fence: Option<NativePatchCommitFence>,
    /// Only positively claimed, never-started work can occupy this slot.
    dispatch: Option<Box<RuntimeNativeFilesystemDispatch>>,
}

/// Opaque producer allocation identity without retaining the producer itself.
/// Gates may carry this identity without creating a worker/owner custody cycle.
#[derive(Clone)]
pub(crate) struct NativeFilesystemProducerIdentity(Arc<()>);
impl PartialEq for NativeFilesystemProducerIdentity {
    /// Unit value equality would alias every producer; compare actual allocation.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for NativeFilesystemProducerIdentity {}

/// Shared custody retained independently by root service and actor registry.
struct Inner {
    /// Original allocation identity survives in gates without retaining this owner.
    identity: NativeFilesystemProducerIdentity,
    /// One completed original handoff survives lost replies, without self-custody.
    transfer: Mutex<Option<crate::runtime::agent::NativeFilesystemTransfer>>,
    /// Positive no-dispatch data, never stored as an execution join.
    refusal: Mutex<Option<NativeFilesystemRefusal>>,
    /// Exact no-dispatch canonical/storage handoff, separate from joined transfer.
    refusal_transfer: Mutex<Option<crate::runtime::agent::NativeFilesystemRefusalTransfer>>,
    /// Exact opaque actor attempt whose work may be installed once.
    attempt: NativeFilesystemAttempt,
    /// Bounded synchronous claim/start/close transition owner.
    admission: Mutex<Admission>,
    /// Wakes retirement after a claim reservation finishes installing custody.
    claim_changed: tokio::sync::Notify,
    /// One original archive verifier remains root-owned across actor replacement.
    archive: Mutex<Option<archive::ArchiveWorkerOwner>>,
    /// Actual blocking task handle and serialized execution state.
    execution: tokio::sync::Mutex<Execution>,
    /// Original terminal outcome, published only by the execution owner.
    joined: OnceLock<Arc<NativePatchWorkerOutcome>>,
    /// Original endpoint journal bounded by admitted operations and diff budget;
    /// live delivery exposes only its first 64 confirmations.
    progress: Mutex<
        Vec<Arc<crate::runtime::processes::native_patch::worker::NativePatchEndpointReceipt>>,
    >,
    /// Encoded immutable fact bytes, updated only under the progress journal lock.
    progress_fact_bytes: std::sync::atomic::AtomicUsize,
    /// Actual budget reader handle survives its caller and is joined at retirement.
    budget: tokio::sync::Mutex<Option<budget::Worker>>,
}

impl Drop for Inner {
    /// Signals cooperative cancellation on last-owner loss without claiming join.
    fn drop(&mut self) {
        if let Ok(admission) = self.admission.get_mut()
            && let Some(fence) = &admission.fence
        {
            fence.cancel();
        }
        if let Ok(Some(owner)) = self.archive.get_mut() {
            let _ = owner.receipt.close_for_replacement();
        }
    }
}

/// Closes a claim reservation if its synchronous actor callback unwinds.
struct ClaimReservation<'a> {
    /// Original shared owner, never a new replacement admission allocation.
    inner: &'a Inner,
    /// Normal completion has already installed or rejected the original claim.
    completed: bool,
}

impl Drop for ClaimReservation<'_> {
    /// Unwind releases waiting retirement without permitting a later producer.
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut admission) = self.inner.admission.lock() {
                admission.closed = true;
                admission.claiming = false;
                if let Some(fence) = &admission.fence {
                    fence.cancel();
                }
            }
            self.inner.claim_changed.notify_waiters();
        }
    }
}

/// Reduce-only root stop control, independent of the driver state mutex.
/// Its weak owner cannot keep a producer/task alive or attest retirement.
#[derive(Clone)]
pub(crate) struct NativeFilesystemProducerStop {
    /// Shared original queue fence, granting cancellation only.
    attempt: NativeFilesystemAttempt,
    /// Never strongly retains a producer or its actual worker handles.
    owner: std::sync::Weak<Inner>,
}
impl NativeFilesystemProducerStop {
    /// Signals the original attempt atomically before any admission lock waits.
    pub(crate) fn fence(&self) {
        self.attempt.cancel();
    }

    /// Fences queued work first, then closes local admission when available.
    /// Poisoned admission still has its attempt fenced; actual retirement must
    /// report that poison rather than treating this stop request as evidence.
    pub(crate) fn request_stop(&self) {
        self.attempt.cancel();
        if let Some(owner) = self.owner.upgrade()
            && let Ok(mut admission) = owner.admission.lock()
        {
            admission.closed = true;
        }
    }
}

/// Exact per-offer producer registration, not an execution or settlement receipt.
#[derive(Clone)]
pub(crate) struct NativeFilesystemProducer(Arc<Inner>);

impl NativeFilesystemProducer {
    /// Creates a candidate with a non-owning source enrollment reference.
    /// Actual root enrollment must complete before its claim future can poll.
    pub(crate) fn new(attempt: NativeFilesystemAttempt) -> Self {
        Self(Arc::new(Inner {
            identity: NativeFilesystemProducerIdentity(Arc::new(())),
            transfer: Mutex::new(None),
            refusal: Mutex::new(None),
            refusal_transfer: Mutex::new(None),
            attempt: attempt.non_owning(),
            admission: Mutex::new(Admission {
                closed: false,
                claiming: false,
                work: None,
                fence: None,
                dispatch: None,
            }),
            claim_changed: tokio::sync::Notify::new(),
            archive: Mutex::new(None),
            execution: tokio::sync::Mutex::new(Execution::Unstarted),
            joined: OnceLock::new(),
            progress: Mutex::new(Vec::new()),
            progress_fact_bytes: std::sync::atomic::AtomicUsize::new(0),
            budget: tokio::sync::Mutex::new(None),
        }))
    }

    /// Enrolls the exact root allocation before any claim poll. A completed
    /// historical transfer remains valid after source enrollment has ended.
    /// This grants no scope/worker rights and rejects lookalike replacement.
    pub(crate) fn register_root(&self) -> Result<()> {
        if self
            .transfer_acknowledgement()?
            .is_some_and(|ack| ack.belongs_to(self))
        {
            return Ok(());
        }
        if self
            .refusal_acknowledgement()?
            .is_some_and(|ack| ack.belongs_to(self))
        {
            return Ok(());
        }
        self.0.attempt.register_root(self)
    }

    /// Creates reduce-only cancellation without strongly retaining this owner.
    pub(crate) fn stop_control(&self) -> NativeFilesystemProducerStop {
        NativeFilesystemProducerStop {
            attempt: self.0.attempt.clone(),
            owner: Arc::downgrade(&self.0),
        }
    }

    /// Reports closed admission without starting or consuming original work.
    pub(crate) fn is_closed(&self) -> Result<bool> {
        self.0
            .admission
            .lock()
            .map(|admission| admission.closed)
            .map_err(|_| MezError::invalid_state("native filesystem admission lock poisoned"))
    }

    /// Returns exact actor identity; numeric labels cannot create this handle.
    pub(crate) fn attempt(&self) -> &NativeFilesystemAttempt {
        &self.0.attempt
    }

    /// Reports actual installed original work, not whether a reply was observed.
    pub(crate) fn is_claimed(&self) -> Result<bool> {
        Ok(self
            .0
            .admission
            .lock()
            .map_err(|_| MezError::invalid_state("native filesystem admission lock poisoned"))?
            .work
            .is_some())
    }

    /// Returns non-owning identity metadata for an actual registered producer.
    pub(crate) fn identity(&self) -> NativeFilesystemProducerIdentity {
        self.0.identity.clone()
    }

    /// Tests retained allocation identity, not equal attempt labels alone.
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Installs the actual dispatch synchronously inside serialized actor claim.
    /// Closed or already claimed owners do not call the issuance closure. The
    /// actor must retain this allocation before its closure issues any producer.
    pub(crate) fn claim_with(
        &self,
        claim: impl FnOnce(&NativeFilesystemAttempt) -> Result<Option<RuntimeNativeFilesystemDispatch>>,
    ) -> Result<bool> {
        {
            let mut admission = self.0.admission.lock().map_err(|_| {
                MezError::invalid_state("native filesystem admission lock poisoned")
            })?;
            if admission.closed || admission.claiming || admission.work.is_some() {
                return Ok(false);
            }
            admission.claiming = true;
        }
        let mut reservation = ClaimReservation {
            inner: &self.0,
            completed: false,
        };
        // Actor policy/source checks may perform synchronous I/O. Do not
        // hold the producer lock across that callback: root cancellation must
        // remain nonblocking even while claim preparation is outstanding.
        let result = claim(&self.0.attempt);
        let mut admission =
            self.0.admission.lock().map_err(|_| {
                MezError::invalid_state("native filesystem admission lock poisoned")
            })?;
        admission.claiming = false;
        let result = match result {
            Ok(Some(mut dispatch)) => {
                if dispatch.attempt != self.0.attempt {
                    dispatch.fence.cancel();
                    Err(MezError::conflict(
                        "native filesystem producer received another attempt",
                    ))
                } else {
                    // A retained dispatch must not own the enrollment cell that
                    // in turn owns this producer/actual worker handle.
                    dispatch.attempt = dispatch.attempt.non_owning();
                    if admission.closed {
                        dispatch.fence.cancel();
                    }
                    admission.work = Some(Arc::clone(&dispatch.work));
                    admission.fence = Some(dispatch.fence.clone());
                    admission.dispatch = Some(Box::new(dispatch));
                    Ok(!admission.closed)
                }
            }
            Ok(None) => Ok(false),
            Err(error) => Err(error),
        };
        reservation.completed = true;
        self.0.claim_changed.notify_waiters();
        result
    }

    /// Closes admission and signals issued work before waiting for any join.
    /// InFlight reports a held commit guard, not a stopped producer or mutation.
    pub(crate) fn close(&self) -> Result<Option<NativePatchFenceStatus>> {
        // Closing an unpolled root owner must fence its queued actor source too.
        // Drop of an unregistered lookalike is deliberately not this operation.
        self.0.attempt.cancel();
        let mut admission =
            self.0.admission.lock().map_err(|_| {
                MezError::invalid_state("native filesystem admission lock poisoned")
            })?;
        admission.closed = true;
        Ok(admission.fence.as_ref().map(NativePatchCommitFence::cancel))
    }

    /// Starts claimed work once, storing the actual handle before yielding.
    /// Producer identity and the exact fence remain retained in admission state.
    pub(crate) async fn start(
        &self,
        execute: impl FnOnce(RuntimeNativeFilesystemDispatch) -> NativePatchWorkerOutcome
        + Send
        + 'static,
    ) -> Result<bool> {
        let mut execution = self.0.execution.lock().await;
        if !matches!(*execution, Execution::Unstarted) {
            return Ok(false);
        }
        let mut admission =
            self.0.admission.lock().map_err(|_| {
                MezError::invalid_state("native filesystem admission lock poisoned")
            })?;
        if admission.closed {
            return Ok(false);
        }
        let Some(dispatch) = admission.dispatch.take() else {
            return Ok(false);
        };
        let work = Arc::clone(&dispatch.work);
        *execution = Execution::Running {
            worker: tokio::task::spawn_blocking(move || Arc::new(execute(*dispatch))),
            work,
        };
        Ok(true)
    }

    /// Reads only the original terminal outcome. A concurrent observer cannot
    /// hide published evidence; this never starts work or consumes a handle.
    pub(crate) fn joined_outcome(&self) -> Option<Arc<NativePatchWorkerOutcome>> {
        self.0.joined.get().map(Arc::clone)
    }

    /// Holds the actual observer lock while the actor checks terminal evidence.
    #[cfg(test)]
    pub(crate) async fn hold_execution_for_tests(&self) -> impl Drop + '_ {
        self.0.execution.lock().await
    }

    /// Requires every actual captured confirmation in the raw outcome before
    /// canonical projection or transfer. Missing/revised facts or poisoned custody
    /// fail; the journal includes endpoints beyond live display in worker order.
    pub(crate) fn validate_confirmed_outcome(&self, raw: &NativePatchWorkerOutcome) -> Result<()> {
        let progress = self
            .0
            .progress
            .lock()
            .map_err(|_| MezError::invalid_state("filesystem confirmation custody poisoned"))?;
        if progress.len() <= raw.receipts.len()
            && progress
                .iter()
                .zip(&raw.receipts)
                .all(|(captured, actual)| captured.as_ref() == actual)
        {
            Ok(())
        } else {
            Err(MezError::conflict(
                "filesystem outcome omits retained confirmed endpoints",
            ))
        }
    }

    /// Recovers the one original actor-installed acknowledgement after reply loss.
    pub(crate) fn transfer_acknowledgement(
        &self,
    ) -> Result<Option<crate::runtime::agent::NativeFilesystemTransfer>> {
        Ok(self
            .0
            .transfer
            .lock()
            .map_err(|_| MezError::invalid_state("filesystem transfer custody poisoned"))?
            .clone())
    }

    /// Installs opaque actor-issued evidence before synchronous owner removal.
    /// No caller scalar can construct it; changing an accepted transfer fails.
    pub(crate) fn retain_transfer_acknowledgement(
        &self,
        acknowledgement: crate::runtime::agent::NativeFilesystemTransfer,
    ) -> Result<()> {
        if !acknowledgement.belongs_to(self) {
            return Err(MezError::conflict(
                "filesystem transfer does not match actual joined producer",
            ));
        }
        let mut accepted = self
            .0
            .transfer
            .lock()
            .map_err(|_| MezError::invalid_state("filesystem transfer custody poisoned"))?;
        if accepted.is_some() {
            return Err(MezError::conflict("filesystem transfer already accepted"));
        }
        *accepted = Some(acknowledgement);
        Ok(())
    }

    /// Borrows actual join custody; cancellation of this future cannot remove
    /// the handle or consume an observed immutable outcome. None is unstarted.
    pub(crate) async fn observe(&self) -> Result<Option<Arc<NativePatchWorkerOutcome>>> {
        let mut execution = self.0.execution.lock().await;
        self.observe_locked(&mut execution).await
    }

    /// Cancels before joining and preserves exact never-started evidence. A
    /// blocked OS operation remains owned here; no timeout fabricates its exit.
    pub(crate) async fn retire(&self) -> Result<Option<Arc<NativePatchWorkerOutcome>>> {
        self.close()?;
        // Borrowed observation retains the physical handle if retirement itself
        // is cancelled. A discarded result can withdraw only an unissued claim.
        if self.observe_budget_claim().await.is_err() {
            // The task was positively joined and cannot issue a patch. Keep
            // this local read-worker failure visible without aborting unrelated
            // producers or claiming that any pending patch result settled.
            eprintln!("mezzanine: native filesystem budget reader failed during retirement");
        }
        loop {
            let changed = self.0.claim_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let claiming = self
                .0
                .admission
                .lock()
                .map_err(|_| MezError::invalid_state("native filesystem admission lock poisoned"))?
                .claiming;
            if !claiming {
                break;
            }
            changed.await;
        }
        let mut execution = self.0.execution.lock().await;
        if matches!(*execution, Execution::Unstarted) {
            let mut admission = self.0.admission.lock().map_err(|_| {
                MezError::invalid_state("native filesystem admission lock poisoned")
            })?;
            if let Some(dispatch) = admission.dispatch.take() {
                self.publish_joined_outcome(
                    &mut execution,
                    Arc::new(execution::unstarted(&dispatch.work.identity)),
                )?;
            }
        }
        let outcome = self.observe_locked(&mut execution).await;
        drop(execution);
        if let Some((_, receipt)) = self.archive_worker()? {
            receipt.observe().await?;
        }
        outcome
    }

    /// Observes an actual task while retaining its handle across each await.
    async fn observe_locked(
        &self,
        execution: &mut Execution,
    ) -> Result<Option<Arc<NativePatchWorkerOutcome>>> {
        if let Execution::Running { worker, work } = execution {
            let result = worker.await;
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    let mut lost = execution::lost(&work.identity, error.is_cancelled());
                    // A failed join proves neither absent effects nor completed
                    // operations. Preserve only actual post-commit receipts
                    // already captured in the bounded prefix. Poison recovery
                    // retains those immutable facts without claiming success.
                    let progress = match self.0.progress.lock() {
                        Ok(progress) => progress,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    lost.receipts
                        .extend(progress.iter().map(|receipt| (**receipt).clone()));
                    Arc::new(lost)
                }
            };
            self.publish_joined_outcome(execution, outcome)?;
        }
        match execution {
            Execution::Unstarted => Ok(None),
            Execution::Joined => self.joined_outcome().map(Some).ok_or_else(|| {
                MezError::invalid_state("native filesystem joined outcome unavailable")
            }),
            Execution::Running { .. } => Err(MezError::invalid_state(
                "native filesystem join did not retain outcome",
            )),
        }
    }

    /// Publishes under the serialized execution owner, after actual observation
    /// or positive proof that the original dispatch never started.
    fn publish_joined_outcome(
        &self,
        execution: &mut Execution,
        outcome: Arc<NativePatchWorkerOutcome>,
    ) -> Result<()> {
        *execution = Execution::Joined;
        self.0.joined.set(outcome).map_err(|_| {
            MezError::invalid_state("native filesystem joined outcome was already published")
        })
    }
}
