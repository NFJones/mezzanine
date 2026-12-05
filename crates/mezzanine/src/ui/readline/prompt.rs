//! Product prompt adapter for mux-owned readline editing state.
//!
//! The mux crate owns prompt-buffer transitions, reverse search, multiline
//! navigation, and baseline terminal input. Mezzanine retains command/agent
//! prefixes plus selector discovery and completion policy.
//!
//! Retained selection is valid only for its current surface and last applied
//! line/cursor. Authoritative cwd or runtime-candidate changes retire it without
//! rewriting the draft. Render clones share operational caches, so cache keys
//! include exact completion inputs rather than relying on clone-local revisions.
//! Filesystem discovery remains prompt-owned and exact-key/generation fenced.

use crate::error::Result;
use crate::ui::selector::{
    AsyncFilesystemSelectorCandidates, AsyncFilesystemSelectorSnapshot, SelectorExtraCandidate,
    SelectorSurface, shadow_hint_with_extra_and_filesystem_candidates,
    start_active_selector_with_extra_and_filesystem_candidates,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::AGENT_PROMPT_TEXT_PREFIX;
use super::types::{ReadlinePrompt, ReadlinePromptKind, SelectorCatalog};
use mez_mux::readline::{ReadlineOutcome, ReadlinePromptMode, ReadlinePromptRenderSnapshot};
use mez_mux::selector::SelectorShadowHint;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadlinePromptRenderSnapshotKey {
    kind: ReadlinePromptKind,
    rendered_reverse_search: Option<String>,
    rendered_line: String,
    line: String,
    draft: mez_mux::readline::ReadlineDraft,
    cursor: usize,
    selector_revision: u64,
    selector_working_directory: Option<PathBuf>,
    selector_extra_candidates: SelectorCatalog,
    filesystem_completion_generation: Option<u64>,
}

#[derive(Debug, Default)]
struct ReadlinePromptRenderSnapshotCacheState {
    entry: Option<(
        ReadlinePromptRenderSnapshotKey,
        ReadlinePromptRenderSnapshot,
    )>,
    misses: u64,
}

/// Clone-safe operational cache for prompt render projections.
#[derive(Debug, Clone, Default)]
pub(super) struct ReadlinePromptRenderSnapshotCache {
    state: Arc<Mutex<ReadlinePromptRenderSnapshotCacheState>>,
}

impl ReadlinePromptRenderSnapshotCache {
    fn get(&self, key: &ReadlinePromptRenderSnapshotKey) -> Option<ReadlinePromptRenderSnapshot> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry
            .as_ref()
            .filter(|(cached_key, _)| cached_key == key)
            .map(|(_, snapshot)| snapshot.clone())
    }

    fn store(&self, key: ReadlinePromptRenderSnapshotKey, snapshot: ReadlinePromptRenderSnapshot) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.misses = state.misses.saturating_add(1);
        state.entry = Some((key, snapshot));
    }

    #[cfg(test)]
    fn misses(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .misses
    }
}

impl ReadlinePrompt {
    /// Creates an empty prompt using mux-owned editing state.
    pub fn new(kind: ReadlinePromptKind) -> Self {
        Self {
            kind,
            state: Default::default(),
            selector: None,
            selector_extra_candidates: SelectorCatalog::default(),
            selector_working_directory: None,
            filesystem_selector_candidates: AsyncFilesystemSelectorCandidates::default(),
            selector_revision: 0,
            render_snapshot_cache: Default::default(),
        }
    }

    /// Records display cells available for the editable prompt body.
    pub fn set_prompt_body_columns(&mut self, columns: usize) {
        self.state.set_prompt_body_columns(columns);
    }

    /// Replaces runtime-provided selector candidates for this prompt.
    pub fn set_selector_extra_candidates(
        &mut self,
        candidates: impl IntoIterator<Item = SelectorExtraCandidate>,
    ) {
        let candidates = candidates.into_iter().collect::<Vec<_>>();
        if &*self.selector_extra_candidates != candidates.as_slice() {
            self.selector = None;
            self.selector_extra_candidates = candidates.into();
            self.selector_revision = self.selector_revision.wrapping_add(1);
        }
    }

    /// Borrows the installed catalog for structural render-sharing tests.
    #[cfg(test)]
    pub(crate) fn selector_catalog_for_tests(&self) -> &[SelectorExtraCandidate] {
        &self.selector_extra_candidates
    }

    /// Replaces the prompt-local cwd and retires selection when it changes.
    ///
    /// The selected draft is preserved; reinstalling the same cwd retains normal
    /// cycling. `None` is a changed context, not permission to reuse old paths.
    pub fn set_selector_working_directory(&mut self, working_directory: Option<PathBuf>) {
        if self.selector_working_directory != working_directory {
            self.selector = None;
            self.selector_revision = self.selector_revision.wrapping_add(1);
        }
        self.selector_working_directory = working_directory;
    }

    /// Computes or reuses one complete prompt render snapshot.
    pub(crate) fn render_snapshot(&self) -> ReadlinePromptRenderSnapshot {
        let filesystem_snapshot = self.filesystem_selector_snapshot();
        let key = ReadlinePromptRenderSnapshotKey {
            kind: self.kind,
            rendered_reverse_search: self.state.rendered_reverse_search(),
            rendered_line: self.state.buffer.rendered_line(),
            line: self.state.buffer.line().to_string(),
            draft: self.state.buffer.draft_snapshot(),
            cursor: self.state.buffer.cursor(),
            selector_revision: self.selector_revision,
            selector_working_directory: self.selector_working_directory.clone(),
            selector_extra_candidates: self.selector_extra_candidates.clone(),
            filesystem_completion_generation: filesystem_snapshot.completion_generation(),
        };
        if let Some(snapshot) = self.render_snapshot_cache.get(&key) {
            return snapshot;
        }
        let snapshot = self.compute_render_snapshot(&key, &filesystem_snapshot);
        self.render_snapshot_cache.store(key, snapshot.clone());
        snapshot
    }

    /// Renders the prompt as plain text for a terminal row.
    pub fn render(&self) -> String {
        self.state
            .rendered_reverse_search()
            .unwrap_or_else(|| format!("{}{}", self.prefix(), self.state.buffer.rendered_line()))
    }

    /// Renders the prompt with transient selector shadow text.
    #[cfg(test)]
    pub fn render_with_shadow_hint(&self) -> String {
        self.render_snapshot().text
    }

    /// Returns the shadow-hint column and width in the rendered prompt.
    #[cfg(test)]
    pub fn rendered_shadow_hint_columns(&self) -> Option<(usize, usize)> {
        self.render_snapshot().shadow_hint_columns
    }

    /// Returns the cursor column in the rendered prompt line.
    pub fn rendered_cursor_column(&self) -> usize {
        self.render_snapshot().cursor_column
    }

    /// Applies raw terminal input with product selector policy around the
    /// mux-owned prompt transition engine.
    pub fn apply_terminal_input(&mut self, input: &[u8]) -> Result<ReadlineOutcome> {
        if let Some(outcome) = self.state.apply_reverse_search_input(input)? {
            self.selector = None;
            return Ok(outcome);
        }
        if input == b"\t" {
            return Ok(self.apply_selector_input(false));
        }
        if input == b"\x1b[Z" {
            return Ok(self.apply_selector_input(true));
        }
        self.selector = None;
        let mode = match self.kind {
            ReadlinePromptKind::Command => ReadlinePromptMode::SingleLine,
            ReadlinePromptKind::Agent => ReadlinePromptMode::Multiline,
        };
        if let Some(outcome) = self.state.apply_mode_input(mode, input) {
            return Ok(outcome);
        }
        Ok(self.state.apply_terminal_input(input)?)
    }

    /// Reports whether incremental reverse search is active.
    pub fn reverse_search_active(&self) -> bool {
        self.state.reverse_search_active()
    }

    /// Clears selector and reverse-search state after whole-buffer replacement.
    pub fn clear_transient_editing_state(&mut self) {
        self.selector = None;
        self.state.clear_reverse_search();
    }

    fn filesystem_selector_snapshot(&self) -> AsyncFilesystemSelectorSnapshot {
        let Some(surface) = self.selector_surface() else {
            return AsyncFilesystemSelectorSnapshot::default();
        };
        self.filesystem_selector_candidates.snapshot(
            surface,
            self.state.buffer.line(),
            self.state.buffer.cursor(),
            self.selector_working_directory.as_deref(),
        )
    }

    fn shadow_hint(
        &self,
        filesystem_snapshot: &AsyncFilesystemSelectorSnapshot,
    ) -> Option<SelectorShadowHint> {
        let surface = self.selector_surface()?;
        shadow_hint_with_extra_and_filesystem_candidates(
            surface,
            self.state.buffer.line(),
            self.state.buffer.cursor(),
            &self.selector_extra_candidates,
            filesystem_snapshot.candidates(),
        )
    }

    fn compute_render_snapshot(
        &self,
        key: &ReadlinePromptRenderSnapshotKey,
        filesystem_snapshot: &AsyncFilesystemSelectorSnapshot,
    ) -> ReadlinePromptRenderSnapshot {
        let hint = key
            .rendered_reverse_search
            .is_none()
            .then(|| self.shadow_hint(filesystem_snapshot))
            .flatten();
        self.state.render_snapshot(
            self.prefix(),
            hint.as_ref()
                .map(|hint| (hint.insert_at, hint.text.as_str())),
        )
    }

    #[cfg(test)]
    pub(crate) fn render_snapshot_misses_for_tests(&self) -> u64 {
        self.render_snapshot_cache.misses()
    }

    /// Completes this prompt's exact filesystem query for runtime fixtures.
    #[cfg(test)]
    pub(crate) fn complete_filesystem_selector_for_tests(&self) {
        if let Some(surface) = self.selector_surface() {
            self.filesystem_selector_candidates.complete_for_tests(
                surface,
                self.state.buffer.line(),
                self.state.buffer.cursor(),
                self.selector_working_directory.as_deref(),
            );
        }
    }

    fn apply_selector_input(&mut self, reverse: bool) -> ReadlineOutcome {
        let Some(surface) = self.selector_surface() else {
            return ReadlineOutcome::Noop;
        };
        if self.selector.as_ref().is_some_and(|selector| {
            selector.surface != surface
                || !selector.selected_line().is_some_and(|(line, cursor)| {
                    line == self.state.buffer.line() && cursor == self.state.buffer.cursor()
                })
                || selector.should_refresh_from_selected_directory(
                    self.state.buffer.line(),
                    self.state.buffer.cursor(),
                )
        }) {
            self.selector = None;
        }
        let selector = match self.selector.as_mut() {
            Some(selector) if selector.surface == surface => {
                let selector = Arc::make_mut(selector);
                if reverse {
                    selector.select_previous();
                } else {
                    selector.select_next();
                }
                &*selector
            }
            _ => {
                let filesystem_snapshot = self.filesystem_selector_candidates.snapshot(
                    surface,
                    self.state.buffer.line(),
                    self.state.buffer.cursor(),
                    self.selector_working_directory.as_deref(),
                );
                let Some(selector) = start_active_selector_with_extra_and_filesystem_candidates(
                    surface,
                    self.state.buffer.line(),
                    self.state.buffer.cursor(),
                    reverse,
                    &self.selector_extra_candidates,
                    filesystem_snapshot.candidates(),
                ) else {
                    self.selector = None;
                    return ReadlineOutcome::Noop;
                };
                self.selector = Some(Arc::new(selector));
                let Some(selector) = self.selector.as_deref() else {
                    return ReadlineOutcome::Noop;
                };
                selector
            }
        };
        let Some((line, cursor)) = selector.selected_line() else {
            self.selector = None;
            return ReadlineOutcome::Noop;
        };
        self.state
            .buffer
            .set_line_and_cursor_preserving_paste_blocks(line, cursor);
        ReadlineOutcome::Edited
    }

    fn selector_surface(&self) -> Option<SelectorSurface> {
        match self.kind {
            ReadlinePromptKind::Command => Some(SelectorSurface::MezzanineCommand),
            ReadlinePromptKind::Agent => Some(SelectorSurface::AgentCommand),
        }
    }

    fn prefix(&self) -> &'static str {
        match self.kind {
            ReadlinePromptKind::Command => ":",
            ReadlinePromptKind::Agent => AGENT_PROMPT_TEXT_PREFIX,
        }
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use mez_mux::selector::{SelectorCandidate, SelectorCandidateKind};

    /// The installed catalog, clone, and warm key must share candidate storage
    /// even when the catalog carries substantial display metadata.
    #[test]
    fn warm_render_key_shares_installed_catalog() {
        let mut prompt = ReadlinePrompt::new(ReadlinePromptKind::Agent);
        prompt.buffer.set_line("ask @catalog-042");
        prompt.set_selector_extra_candidates((0..200).map(|index| {
            SelectorExtraCandidate::new(
                SelectorSurface::AgentCommand,
                "@",
                SelectorCandidate::new(
                    format!("@catalog-{index:03}-fixture"),
                    SelectorCandidateKind::Value,
                    true,
                )
                .with_detail("x".repeat(1024)),
            )
        }));
        let expected = prompt.render_snapshot();
        assert!(expected.text.contains("@catalog-042-fixture"));
        let clone = prompt.clone();
        let installed = prompt.selector_extra_candidates.as_ptr();
        assert_eq!(clone.selector_extra_candidates.as_ptr(), installed);
        for _ in 0..8 {
            assert_eq!(clone.render_snapshot(), expected);
        }
        assert_eq!(prompt.render_snapshot_misses_for_tests(), 1);
        let state = prompt.render_snapshot_cache.state.lock().unwrap();
        let (key, _) = state.entry.as_ref().unwrap();
        assert_eq!(key.selector_extra_candidates.as_ptr(), installed);
    }
}
