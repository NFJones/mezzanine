//! Invocation-local evidence of an expense writer that never started.
//!
//! This is not a general SQLite retry policy, source authority or durable receipt.
//! Only the final idempotent WAL setup refusal and the expense ledger's failed
//! BEGIN IMMEDIATE may record a base BUSY/LOCKED code. Schema acquisition,
//! statements, COMMIT, extended recovery/snapshot codes and arbitrary I/O never
//! qualify. Each original-work execution creates a fresh witness; an intermediate
//! WAL busy that later succeeds cannot poison a subsequent terminal result.

use super::{ExternalUsageCommit, UsageStoreError};

#[cfg(test)]
mod post_writer_tests;
#[cfg(test)]
mod tests;

/// Exact no-expense boundary at which one invocation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalPrecommitPhase {
    /// Idempotent WAL setup failed before an expense transaction was opened.
    WalSetup,
    /// The expense transaction's BEGIN IMMEDIATE failed before it existed.
    LedgerBeginImmediate,
}

/// Raw, allowlisted SQLite refusal metadata; never a credential or ACK.
/// Only the ledger can construct it after an instrumented SQLite failure.
///
/// ```compile_fail
/// use mez_usage_store::{ExternalPrecommitPhase, ExternalPrecommitRefusal};
/// let _ = ExternalPrecommitRefusal {
///     phase: ExternalPrecommitPhase::WalSetup,
///     extended_code: 5,
/// };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalPrecommitRefusal {
    phase: ExternalPrecommitPhase,
    extended_code: i32,
}

impl ExternalPrecommitRefusal {
    /// One of the two explicitly instrumented no-expense boundaries.
    pub fn phase(self) -> ExternalPrecommitPhase {
        self.phase
    }

    /// Original extended code; only exact base BUSY/LOCKED are eligible.
    pub fn extended_code(self) -> i32 {
        self.extended_code
    }

    /// Defends the private retry contract without widening extended-code policy.
    pub fn is_explicit_precommit(self) -> bool {
        matches!(
            self.phase,
            ExternalPrecommitPhase::WalSetup | ExternalPrecommitPhase::LedgerBeginImmediate
        ) && matches!(
            self.extended_code,
            rusqlite::ffi::SQLITE_BUSY | rusqlite::ffi::SQLITE_LOCKED
        )
    }
}

/// Original SQLite diagnostic paired with the refusal from the same invocation.
///
/// A consumer can inspect or consume the diagnostic, but cannot replace it:
/// ```compile_fail
/// use mez_usage_store::{ExternalUsageAttempt, UsageStoreError};
/// fn replace_error(attempt: &mut ExternalUsageAttempt) {
///     if let ExternalUsageAttempt::PrecommitRefused { failure, .. } = attempt {
///         failure.error = UsageStoreError::InvalidState("unrelated failure".into());
///     }
/// }
/// ```
#[derive(Debug)]
pub struct ExternalPrecommitFailure {
    error: UsageStoreError,
    refusal: ExternalPrecommitRefusal,
}

impl ExternalPrecommitFailure {
    /// Returns the exact phase and SQLite code of this refusal.
    pub fn refusal(&self) -> ExternalPrecommitRefusal {
        self.refusal
    }

    /// Returns the original storage diagnostic without mutable access.
    pub fn error(&self) -> &UsageStoreError {
        &self.error
    }

    /// Discards retry evidence and returns the original diagnostic.
    pub fn into_error(self) -> UsageStoreError {
        self.error
    }
}

/// Actual outcome of one original-work invocation, not a reporting receipt.
#[derive(Debug)]
pub enum ExternalUsageAttempt<E = UsageStoreError, T = ExternalUsageCommit> {
    /// Success or a terminal/uncertain error; it must not automatically replay.
    Completed(Result<T, E>),
    /// An instrumented acquisition refused before any expense transaction began.
    #[non_exhaustive]
    PrecommitRefused {
        /// The unmodifiable original diagnostic and refusal.
        failure: ExternalPrecommitFailure,
    },
}

impl<E, T> ExternalUsageAttempt<E, T> {
    /// Flattens private scheduling evidence to the unchanged public store result.
    pub fn into_result(self) -> Result<T, E>
    where
        E: From<UsageStoreError>,
    {
        match self {
            Self::Completed(result) => result,
            Self::PrecommitRefused { failure } => Err(failure.into_error().into()),
        }
    }

    /// Adapts a terminal error at the caller boundary, without changing the
    /// original diagnostic paired with a precommit refusal.
    pub fn map_completed_error<F>(self, map: impl FnOnce(E) -> F) -> ExternalUsageAttempt<F, T> {
        match self {
            Self::Completed(result) => ExternalUsageAttempt::Completed(result.map_err(map)),
            Self::PrecommitRefused { failure } => {
                ExternalUsageAttempt::PrecommitRefused { failure }
            }
        }
    }

    /// Runs the next stage only after success. A storage refusal is carried
    /// forward intact; a caller-local failure cannot inherit its witness.
    pub fn and_then<U>(
        self,
        next: impl FnOnce(T) -> ExternalUsageAttempt<E, U>,
    ) -> ExternalUsageAttempt<E, U> {
        match self {
            Self::Completed(Ok(value)) => next(value),
            Self::Completed(Err(error)) => ExternalUsageAttempt::Completed(Err(error)),
            Self::PrecommitRefused { failure } => {
                ExternalUsageAttempt::PrecommitRefused { failure }
            }
        }
    }
}

/// Fresh stack-local observer shared by this attempt's freeze/open/ledger calls.
/// Only storage may record a refusal, immediately before returning that error.
#[derive(Debug, Default)]
pub struct ExternalUsageAdmissionWitness {
    /// Only this operation's final refused pretransaction boundary.
    refusal: Option<ExternalPrecommitRefusal>,
    /// Fixture-only real SQLite COMMIT-hook refusal, never scheduling evidence.
    #[cfg(test)]
    abort_commit: bool,
}

impl ExternalUsageAdmissionWitness {
    /// Installs a static rejecting SQLite hook only on this test invocation's
    /// already-open ledger connection. The hook creates an actual failed COMMIT;
    /// it never marks precommit evidence or supplies a fabricated worker result.
    #[cfg(test)]
    pub(super) fn install_commit_abort_for_tests(&self, connection: &rusqlite::Connection) {
        if self.abort_commit {
            // SAFETY: the connection owns a live SQLite handle throughout its
            // transaction. The static callback accesses no pointer/context and
            // outlives the connection; SQLite removes it when the handle closes.
            unsafe {
                rusqlite::ffi::sqlite3_commit_hook(
                    connection.handle(),
                    Some(reject_fixture_commit),
                    std::ptr::null_mut(),
                );
            }
        }
    }

    /// Starts a new storage operation without inheriting a prior refusal. The
    /// runtime also creates a fresh witness per attempt; this fence keeps later
    /// validation/schema/statement errors terminal even if a caller reuses one.
    pub(super) fn clear(&mut self) {
        self.refusal = None;
    }

    /// Records only base BUSY/LOCKED at a proven pretransaction return site.
    /// Unexpected extended codes and other errors explicitly leave no witness.
    pub(super) fn refused(&mut self, phase: ExternalPrecommitPhase, error: &rusqlite::Error) {
        self.refusal = match error {
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(
                    code.extended_code,
                    rusqlite::ffi::SQLITE_BUSY | rusqlite::ffi::SQLITE_LOCKED
                ) =>
            {
                Some(ExternalPrecommitRefusal {
                    phase,
                    extended_code: code.extended_code,
                })
            }
            _ => None,
        };
    }

    /// Consumes the invocation observer. Successful outcomes can never request
    /// retry, even if an incorrectly retained witness were present internally.
    pub(super) fn finish<T>(
        self,
        result: Result<T, UsageStoreError>,
    ) -> ExternalUsageAttempt<UsageStoreError, T> {
        match (result, self.refusal) {
            (Err(error), Some(refusal)) => ExternalUsageAttempt::PrecommitRefused {
                failure: ExternalPrecommitFailure { error, refusal },
            },
            (result, _) => ExternalUsageAttempt::Completed(result),
        }
    }
}

/// Returning nonzero asks SQLite to roll back this generated fixture's COMMIT.
/// No context is dereferenced and no thread-local/global scheduling state exists.
#[cfg(test)]
unsafe extern "C" fn reject_fixture_commit(_: *mut std::ffi::c_void) -> i32 {
    1
}
