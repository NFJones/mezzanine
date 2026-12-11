//! Narrow product port for asynchronous native filesystem orchestration.
//!
//! The host sees exact attempt/producer/lease contracts through this boundary,
//! while actor ownership and process-worker implementation modules remain
//! private. Lower-crate semantic and permission contracts are imported directly
//! by callers; this port does not forward or reinterpret those domain types.

pub(crate) use super::agent::native_filesystem::{
    NativeFilesystemAttempt, RuntimeNativeFilesystemDispatch,
};
pub(crate) use super::processes::native_filesystem_producer::{
    NativeFilesystemProducer, NativeFilesystemProducerStop, NativeFilesystemProgress,
    NativeFilesystemProgressRecorder,
};
pub(crate) use super::processes::native_patch::commit::NativePatchCommitFence;
pub(crate) use super::processes::native_patch::lease::{
    NativePatchCommitLease, NativePatchCommitProposal,
};
pub(crate) use super::processes::native_patch::worker::{
    NativePatchAuthority, NativePatchWorkerOutcome, NativePatchWorkerRequest, execute_native_patch,
};

/// Opaque original checked archive admission, separate from producer transfer.
pub(crate) use super::agent::NativeFilesystemArchiveAcceptance;

/// Qualified storage gate, still separate from source/producer transfer.
pub(crate) use super::agent::{
    NativeFilesystemArchiveObservation, NativeFilesystemArchiveSettlement,
};

/// Exact historical source and observed-producer transfer acknowledgement.
pub(crate) use super::agent::NativeFilesystemTransfer;

/// Positive no-dispatch source and distinct original canonical/storage handoff.
pub(crate) use super::agent::NativeFilesystemRefusalTransfer;
pub(crate) use super::processes::native_filesystem_producer::NativeFilesystemRefusal;

/// Actor projection or archive admission outcome, never a transfer receipt.
pub(crate) enum NativeFilesystemProjection<T = bool> {
    /// The normal result of the requested projection or archive check.
    Advanced(T),
    /// The original joined producer and required audit failure remain owned.
    /// This neither accepts audit nor permits replay or continued dispatch.
    RetainedAuditFailure(crate::MezError),
    /// A committed patch's non-executable hook diagnostic was refused before
    /// append. The required hook gate is still failed, not accepted.
    RetainedHookDiagnosticRefusal(crate::MezError),
    /// Verified append refusal retained against the original joined producer.
    RetainedArchiveAppendRefusal(crate::MezError),
}
