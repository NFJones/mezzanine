//! Failures reported by the transcript repository.

use std::io;

/// Stable classifications used by transcript callers to distinguish refusal,
/// absence, contention, and I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptStoreErrorKind {
    InvalidArgs,
    InvalidState,
    Conflict,
    NotFound,
    Forbidden,
    Io,
}

/// Where an individual ordinary append attempt stopped. This is not evidence
/// about earlier attempts or other owners, and does not authorize a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrdinaryAppendFailureStage {
    /// Proposal construction or lane acquisition; receipt admission was not entered.
    Prepare,
    /// Recovery of an earlier edit or placement rewrite failed before receipt
    /// admission. The original recovery owner may already have changed history.
    PreAdmissionRecovery,
    /// The receipt may have changed; raw reconciliation was not entered.
    ReceiptAdmission,
    /// The receipt was admitted; this attempt did not enter raw reconciliation.
    BeforeRawReconciliation,
    /// Raw reconciliation stopped; some rows or metadata may have changed.
    RawReconciliation,
    /// Raw reconciliation succeeded; accounting or its verification stopped.
    RowAccounting,
    /// Raw reconciliation and accounting succeeded; receipt retirement is unproven.
    ReceiptSettlement,
}

/// A transcript failure with its diagnostic and, for filesystem errors, the
/// original I/O kind.
#[derive(Debug, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct TranscriptStoreError {
    kind: TranscriptStoreErrorKind,
    message: String,
    io_kind: Option<io::ErrorKind>,
    raw_row_decode: bool,
    summary_decode: bool,
    /// Set when the exact failure happened before any durable write became
    /// visible, so the same immutable original batch may be retried once.
    local_transcript_precommit_retryable: bool,
    ordinary_append_stage: Option<OrdinaryAppendFailureStage>,
    recovered_prior_history: bool,
    verified_prefix_mismatch: bool,
    verified_receipt_overlap_mismatch: bool,
    overlap_receipt_artifacts_observed_absent: bool,
}

/// Result of a transcript store operation.
pub type Result<T> = std::result::Result<T, TranscriptStoreError>;

impl TranscriptStoreError {
    pub fn new(kind: TranscriptStoreErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            io_kind: None,
            raw_row_decode: false,
            summary_decode: false,
            local_transcript_precommit_retryable: false,
            ordinary_append_stage: None,
            recovered_prior_history: false,
            verified_prefix_mismatch: false,
            verified_receipt_overlap_mismatch: false,
            overlap_receipt_artifacts_observed_absent: false,
        }
    }

    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::InvalidArgs, message)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::InvalidState, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::Forbidden, message)
    }

    /// Records that this failure came from decoding an opened raw archive row.
    pub(super) fn mark_raw_row_decode(mut self) -> Self {
        self.raw_row_decode = true;
        self
    }

    pub(super) fn is_raw_row_decode(&self) -> bool {
        self.raw_row_decode
    }

    /// Distinguishes a malformed derived summary from a namespace or I/O failure.
    pub(super) fn mark_summary_decode(mut self) -> Self {
        self.summary_decode = true;
        self
    }

    pub(super) fn is_summary_decode(&self) -> bool {
        self.summary_decode
    }

    /// Prepends one caller-supplied context label to the diagnostic.
    pub fn with_context(mut self, context: impl AsRef<str>) -> Self {
        self.message = format!("{}: {}", context.as_ref(), self.message);
        self
    }

    /// Marks one local transcript precommit failure as safe to retry.
    pub fn mark_local_transcript_precommit_retryable(self) -> Self {
        Self {
            local_transcript_precommit_retryable: true,
            ..self
        }
    }

    /// Whether this exact failure is safe to retry once with the same batch.
    pub fn local_transcript_precommit_retryable(&self) -> bool {
        self.local_transcript_precommit_retryable
    }

    /// Copies a caller's retry classification onto this failure.
    pub fn with_local_transcript_precommit_retryable(mut self, retryable: bool) -> Self {
        self.local_transcript_precommit_retryable = retryable;
        self
    }

    /// Constructs one classified failure with the original I/O kind.
    pub fn new_with_io(
        kind: TranscriptStoreErrorKind,
        message: impl Into<String>,
        io_kind: Option<io::ErrorKind>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            io_kind,
            raw_row_decode: false,
            summary_decode: false,
            local_transcript_precommit_retryable: false,
            ordinary_append_stage: None,
            recovered_prior_history: false,
            verified_prefix_mismatch: false,
            verified_receipt_overlap_mismatch: false,
            overlap_receipt_artifacts_observed_absent: false,
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::Conflict, message)
    }

    /// Semantic classification, independent of diagnostic text.
    pub fn kind(&self) -> TranscriptStoreErrorKind {
        self.kind
    }

    /// Diagnostic message without the classification prefix.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Original I/O kind, when the underlying operation provided one.
    pub fn io_kind(&self) -> Option<io::ErrorKind> {
        self.io_kind
    }

    /// Stage observed by the ordinary append owner, if this error came from
    /// an accounted commit. This reports only the current physical attempt.
    pub fn ordinary_append_stage(&self) -> Option<OrdinaryAppendFailureStage> {
        self.ordinary_append_stage
    }

    pub(super) fn at_ordinary_append_stage(mut self, stage: OrdinaryAppendFailureStage) -> Self {
        self.ordinary_append_stage = Some(stage);
        self
    }

    /// Whether this ordinary append settled an earlier RAW edit or row-origin
    /// rewrite before failing.
    /// False does not rule out interrupted recovery or other earlier effects.
    pub fn recovered_prior_history(&self) -> bool {
        self.recovered_prior_history
    }

    pub(super) fn after_prior_history_recovery(mut self, recovered: bool) -> Self {
        self.recovered_prior_history |= recovered;
        self
    }

    /// A complete observed prefix differed from the expectation after the
    /// store requalified the selected RAW descriptor. Not a durability seal.
    pub fn is_verified_prefix_mismatch(&self) -> bool {
        self.verified_prefix_mismatch
    }

    pub(super) fn mark_verified_prefix_mismatch(mut self) -> Self {
        self.verified_prefix_mismatch = true;
        self
    }

    /// An ordinary receipt was refused because a complete, stable RAW scan
    /// found a different row at a proposed sequence. This is not proof that
    /// an earlier attempt left no effects, and does not authorize a retry.
    pub fn is_verified_receipt_overlap_mismatch(&self) -> bool {
        self.verified_receipt_overlap_mismatch
    }

    /// Whether, on a verified overlap refusal, the ordinary append observed
    /// neither its exact receipt name nor its staging name under the mutation
    /// lease. This is not proof of first dispatch, absence of other receipts,
    /// or absence of prior writes. False includes an unqualified observation.
    pub fn overlap_receipt_artifacts_observed_absent(&self) -> bool {
        self.overlap_receipt_artifacts_observed_absent
    }

    pub(super) fn mark_verified_receipt_overlap_mismatch(mut self, artifacts_absent: bool) -> Self {
        self.verified_receipt_overlap_mismatch = true;
        self.overlap_receipt_artifacts_observed_absent = artifacts_absent;
        self
    }
}

impl From<io::Error> for TranscriptStoreError {
    fn from(error: io::Error) -> Self {
        Self {
            kind: TranscriptStoreErrorKind::Io,
            message: error.to_string(),
            io_kind: Some(error.kind()),
            raw_row_decode: false,
            summary_decode: false,
            local_transcript_precommit_retryable: false,
            ordinary_append_stage: None,
            recovered_prior_history: false,
            verified_prefix_mismatch: false,
            verified_receipt_overlap_mismatch: false,
            overlap_receipt_artifacts_observed_absent: false,
        }
    }
}

impl From<mez_sqlite::MezSqliteError> for TranscriptStoreError {
    fn from(error: mez_sqlite::MezSqliteError) -> Self {
        use mez_sqlite::MezSqliteErrorKind as Sqlite;
        let kind = match error.kind() {
            Sqlite::InvalidArgs => TranscriptStoreErrorKind::InvalidArgs,
            Sqlite::InvalidState => TranscriptStoreErrorKind::InvalidState,
            Sqlite::Conflict => TranscriptStoreErrorKind::Conflict,
            Sqlite::Forbidden => TranscriptStoreErrorKind::Forbidden,
        };
        Self::new(kind, error.message())
    }
}

impl From<mez_agent::TranscriptContractError> for TranscriptStoreError {
    fn from(error: mez_agent::TranscriptContractError) -> Self {
        Self::invalid_args(error.to_string())
    }
}

impl From<rusqlite::Error> for TranscriptStoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::new(TranscriptStoreErrorKind::Io, error.to_string())
    }
}

impl From<mez_agent::context::AgentContextError> for TranscriptStoreError {
    fn from(error: mez_agent::context::AgentContextError) -> Self {
        Self::invalid_state(error.to_string())
    }
}

impl From<mez_agent::token_budget::BudgetMembershipError> for TranscriptStoreError {
    fn from(error: mez_agent::token_budget::BudgetMembershipError) -> Self {
        Self::invalid_args(error.to_string())
    }
}

impl From<mez_agent::messaging::MessageError> for TranscriptStoreError {
    fn from(error: mez_agent::messaging::MessageError) -> Self {
        use mez_agent::messaging::MessageErrorKind as Message;
        let kind = match error.kind() {
            Message::InvalidArgs => TranscriptStoreErrorKind::InvalidArgs,
            Message::InvalidState | Message::Capacity => TranscriptStoreErrorKind::InvalidState,
            Message::Conflict => TranscriptStoreErrorKind::Conflict,
            Message::NotFound => TranscriptStoreErrorKind::NotFound,
            Message::Forbidden => TranscriptStoreErrorKind::Forbidden,
        };
        Self::new(kind, error.message())
    }
}
