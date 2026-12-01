//! Storage failures and the provenance needed to classify them at the product edge.

/// Errors from reading or writing the usage ledger.
#[derive(Debug, thiserror::Error)]
pub enum UsageStoreError {
    /// The request contains an invalid or out-of-range value.
    #[error("InvalidArgs: {0}")]
    InvalidArgs(String),
    /// Stored data violates a usage-ledger invariant.
    #[error("InvalidState: {0}")]
    InvalidState(String),
    /// Replay or concurrent state does not match the original operation.
    #[error("Conflict: {0}")]
    Conflict(String),
    /// The operation lacked the original authority evidence required by the ledger.
    #[error("Forbidden: {0}")]
    Forbidden(String),
    /// A bounded durable namespace or checkpoint is full.
    #[error("RateLimited: {0}")]
    RateLimited(String),
    /// Shared read-only SQLite admission refused the operation.
    #[error(transparent)]
    SharedSqlite(#[from] mez_sqlite::MezSqliteError),
    /// SQLite failed to read or commit durable data.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// SQLite could not open an existing ledger.
    #[error("{context}: {error}")]
    DatabaseOpen {
        /// Identifies the attempted open operation.
        context: &'static str,
        /// Original SQLite failure.
        #[source]
        error: rusqlite::Error,
    },
    /// A budget receipt's immediate transaction could not begin due to contention.
    #[error("Io: {0}")]
    BudgetReceiptBeginContended(#[source] rusqlite::Error),
    /// Original error from the pinned transcript binding owner.
    #[error(transparent)]
    Transcript(#[from] mez_transcript_store::TranscriptStoreError),
    /// Final WAL setup error, before application writes or migration admission.
    #[error("InvalidState: token usage WAL initialization failed: {0}")]
    WalSetup(#[source] rusqlite::Error),
    /// Filesystem failure while preparing the private ledger.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<mez_agent::token_budget::BudgetMembershipError> for UsageStoreError {
    fn from(error: mez_agent::token_budget::BudgetMembershipError) -> Self {
        Self::InvalidArgs(error.to_string())
    }
}

impl From<mez_agent::TranscriptContractError> for UsageStoreError {
    fn from(error: mez_agent::TranscriptContractError) -> Self {
        Self::InvalidArgs(error.to_string())
    }
}

impl UsageStoreError {
    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self::InvalidArgs(message.into())
    }

    pub(crate) fn invalid_state(message: impl Into<String>) -> Self {
        Self::InvalidState(message.into())
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden(message.into())
    }

    pub(crate) fn rate_limited(message: impl Into<String>) -> Self {
        Self::RateLimited(message.into())
    }
}
