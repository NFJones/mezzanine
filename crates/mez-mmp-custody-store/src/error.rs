use std::{io, sync::Arc};

/// Storage diagnostics retain their original classification at the product edge.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CustodyStoreError {
    #[error("InvalidArgs: {0}")]
    InvalidArgs(String),
    #[error("InvalidState: {0}")]
    InvalidState(String),
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Capacity: {0}")]
    Capacity(String),
    #[error("Io: {0}")]
    Io(#[from] Arc<io::Error>),
    #[error(transparent)]
    Transcript(Arc<mez_transcript_store::TranscriptStoreError>),
    #[error(transparent)]
    Message(#[from] mez_agent::messaging::MessageError),
    #[error(transparent)]
    Integrity(Arc<mez_sqlite::MezSqliteError>),
    #[error("InvalidArgs: {0}")]
    ContextAssembly(String),
}

pub type Result<T> = std::result::Result<T, CustodyStoreError>;

impl CustodyStoreError {
    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self::InvalidArgs(message.into())
    }

    pub(crate) fn invalid_state(message: impl Into<String>) -> Self {
        Self::InvalidState(message.into())
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// Reports a real storage-full/read-only/permission refusal that a
    /// caller may surface only after proving the original untouched.
    pub(crate) fn is_capacity(&self) -> bool {
        matches!(self, Self::Capacity(_))
    }

    pub(crate) fn io_kind(&self) -> Option<io::ErrorKind> {
        match self {
            Self::Io(error) => Some(error.kind()),
            Self::Transcript(error) => error.io_kind(),
            _ => None,
        }
    }
}

impl From<io::Error> for CustodyStoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(Arc::new(error))
    }
}

impl From<mez_transcript_store::TranscriptStoreError> for CustodyStoreError {
    fn from(error: mez_transcript_store::TranscriptStoreError) -> Self {
        Self::Transcript(Arc::new(error))
    }
}

impl From<mez_sqlite::MezSqliteError> for CustodyStoreError {
    fn from(error: mez_sqlite::MezSqliteError) -> Self {
        Self::Integrity(Arc::new(error))
    }
}

impl From<mez_agent::TranscriptContractError> for CustodyStoreError {
    fn from(error: mez_agent::TranscriptContractError) -> Self {
        Self::invalid_args(error.to_string())
    }
}

impl From<mez_agent::AgentContextError> for CustodyStoreError {
    fn from(error: mez_agent::AgentContextError) -> Self {
        Self::ContextAssembly(error.message().to_owned())
    }
}
