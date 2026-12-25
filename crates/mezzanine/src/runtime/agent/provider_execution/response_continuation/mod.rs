//! Owned positions in application of an already-ingested provider response.
//!
//! Accounting, response chronology and ID scoping precede this boundary. Moving
//! a continuation must never call that ingestion prefix again. These values are
//! not Clone, a budget grant, a second execution queue or restart/replay state.
//! Config suspension retains one original suffix per turn while detached;
//! writer-ordered inline-effect admission remains separate work.

use super::super::outcome::RuntimeTerminalActionObservations;
use super::super::{AgentTurnExecution, AgentTurnRecord, ModelProfile};
use crate::error::Result;

mod config_phase;
mod metadata_phase;

/// Original position before MCP directory lookup or agent discovery. Only its
/// nonclone pass can consume a writer permit; response is diagnostic/suffix
/// custody and never a substitute pass.
#[derive(Debug)]
pub(in crate::runtime::agent) struct MetadataContinuation {
    pub(in crate::runtime::agent) response: ResponseContinuation,
    pub(in crate::runtime::agent) actions_before_metadata: usize,
    pub(in crate::runtime::agent) family:
        super::super::metadata_effects::RuntimeMetadataEffectFamily,
    pub(in crate::runtime::agent) metadata:
        super::super::metadata_effects::RuntimeMetadataEffectExecution,
    /// Exact read-only successor generation; never a metadata grant.
    pub(super) fork_generation: Option<u64>,
}

/// Original post-ingestion source and actor observation order, before local
/// action families. Captured settings and identity travel with the execution;
/// they must not be reconstructed from a newer turn or pane execution cache.
#[derive(Debug)]
pub(in crate::runtime::agent) struct ResponseContinuation {
    pub(super) turn: AgentTurnRecord,
    pub(super) model_profile: ModelProfile,
    pub(super) provider_id: String,
    pub(super) execution: AgentTurnExecution,
    pub(super) observations: RuntimeTerminalActionObservations,
    pub(super) defer_external_actions: bool,
    /// Original destination check carried through deeper asynchronous phases.
    pub(super) search_workspace: Option<Box<SearchSuffixWorkspace>>,
}

/// Position after the early local/external families. A checked fork result is
/// carried with its original read, never borrowed from mutable current history.
/// Consuming this value cannot repeat skills, messages, discovery or network.
#[derive(Debug)]
pub(in crate::runtime::agent) struct SpawnContinuation {
    pub(super) response: ResponseContinuation,
    pub(super) actions_before_spawn: usize,
    pub(super) prepared_fork: Option<(
        crate::runtime::control::RuntimeSubagentForkReadWork,
        Result<crate::runtime::control::RuntimeSubagentForkSnapshot>,
    )>,
}

/// Workspace and store destinations at the point the original local phase parks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runtime) struct SearchSuffixWorkspace {
    pub(super) directory: Option<std::path::PathBuf>,
    pub(super) config_root: Option<std::path::PathBuf>,
    pub(super) issue_database: Option<crate::storage::issues::IssueDatabasePath>,
    pub(super) issue_project: Option<String>,
    pub(super) memory_scopes: Vec<mez_agent::memory::MemoryScope>,
}

#[derive(Debug)]
pub(in crate::runtime::agent) struct RetainedSearchSuffix {
    pub(super) source: SpawnContinuation,
    pub(super) workspace: SearchSuffixWorkspace,
}

/// Exact remaining families after spawn/close. A detached primary may suspend
/// this source before config, but cannot let persistence or shell overtake it.
#[derive(Debug)]
pub(in crate::runtime::agent) struct ConfigContinuation {
    pub(in crate::runtime::agent) response: ResponseContinuation,
    pub(in crate::runtime::agent) actions_before_config: usize,
    /// Exact original pass across writer observation, never rebuilt from the
    /// canonical projection or the cloneable transport descriptor.
    pub(in crate::runtime::agent) config:
        Option<super::super::config_change::RuntimeConfigEffectExecution>,
}
