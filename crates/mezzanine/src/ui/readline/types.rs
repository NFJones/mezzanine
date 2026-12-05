//! Readline data types and IO traits.
//!
//! These definitions describe edits, outcomes, prompt kinds, loop configuration,
//! and state containers while leaving behavior to focused sibling modules.

use crate::ui::selector::{
    AsyncFilesystemSelectorCandidates, SelectorExtraCandidate, SelectorSurface,
};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::Arc;

use mez_mux::readline::ReadlinePromptState;

/// Immutable runtime candidates shared by a prompt and its render snapshots.
/// Independent prompt branches still compare by value if they installed
/// different allocations, even if their local revisions are equal.
#[derive(Debug, Clone, Default)]
pub(super) struct SelectorCatalog(Arc<[SelectorExtraCandidate]>);

impl From<Vec<SelectorExtraCandidate>> for SelectorCatalog {
    fn from(candidates: Vec<SelectorExtraCandidate>) -> Self {
        Self(candidates.into())
    }
}

impl Deref for SelectorCatalog {
    type Target = [SelectorExtraCandidate];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PartialEq for SelectorCatalog {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl Eq for SelectorCatalog {}

/// The interactive surface using a readline buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadlinePromptKind {
    /// Represents the Command case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Command,
    /// Represents the Agent case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Agent,
}

/// A prompt instance for one interactive command surface.
#[derive(Debug)]
pub struct ReadlinePrompt {
    /// Stores the kind value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub kind: ReadlinePromptKind,
    /// Stores the buffer value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub state: ReadlinePromptState,
    /// Stores the selector value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub selector: Option<Arc<mez_mux::selector::ActiveSelector<SelectorSurface>>>,
    /// Runtime-provided selector candidates scoped to this prompt instance.
    ///
    /// These values are refreshed by the owning runtime before user input is
    /// applied so completions can include dynamic objects such as saved agent
    /// conversation ids without making the selector depend on runtime state.
    pub(super) selector_extra_candidates: SelectorCatalog,
    /// Prompt-local working directory used for relative path completion.
    ///
    /// Runtime-owned prompt surfaces refresh this value before applying input
    /// so selector filesystem candidates resolve against the active pane cwd
    /// instead of the Mez server process working directory.
    pub selector_working_directory: Option<PathBuf>,
    /// Prompt-owned single-worker filesystem candidate snapshot.
    ///
    /// Cloned render projections share the worker, while exact query/cwd keys
    /// and generation checks prevent stale scans from changing newer prompts.
    pub(super) filesystem_selector_candidates: AsyncFilesystemSelectorCandidates,
    /// Monotonic revision of runtime candidates and completion cwd inputs.
    pub(super) selector_revision: u64,
    /// Operational render cache excluded from prompt value semantics.
    pub(super) render_snapshot_cache: super::prompt::ReadlinePromptRenderSnapshotCache,
}

impl Clone for ReadlinePrompt {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            state: self.state.clone(),
            selector: self.selector.clone(),
            selector_extra_candidates: self.selector_extra_candidates.clone(),
            selector_working_directory: self.selector_working_directory.clone(),
            filesystem_selector_candidates: self.filesystem_selector_candidates.clone(),
            selector_revision: self.selector_revision,
            render_snapshot_cache: self.render_snapshot_cache.clone(),
        }
    }
}

impl PartialEq for ReadlinePrompt {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.state == other.state
            && self.selector == other.selector
            && self.selector_extra_candidates == other.selector_extra_candidates
            && self.selector_working_directory == other.selector_working_directory
    }
}

impl Eq for ReadlinePrompt {}

impl Deref for ReadlinePrompt {
    type Target = ReadlinePromptState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for ReadlinePrompt {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

/// Stateful terminal-input decoder for readline prompt surfaces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadlineInputDecoder {
    /// Dependency-neutral terminal sequence decoder owned by `mez-mux`.
    pub(super) inner: mez_mux::readline::ReadlineTerminalInputDecoder,
}
