//! Prompt editing state independent of product selector and rendering policy.
//!
//! This module owns the state transitions shared by command and multiline
//! prompt surfaces: buffer ownership, reverse history search, baseline terminal
//! input, multiline insertion, Escape clearing, and visible-row navigation.
//! Product crates remain responsible for prefixes, completion candidates, and
//! selector presentation.

use std::sync::Arc;

use super::{
    ReadlineBuffer, ReadlineDraft, ReadlineEdit, ReadlineOutcome, ReadlineSourceProjection,
    apply_readline_terminal_input, readline_input_is_ctrl_r, readline_input_is_ctrl_shift_r,
};
use crate::{MuxError, Result};
use unicode_width::UnicodeWidthStr;

/// Display values and entered-source associations for one exact prompt state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadlinePromptRenderSnapshot {
    /// Complete prompt text including any transient shadow hint.
    pub text: String,
    /// Cursor column in terminal display cells.
    pub cursor_column: usize,
    /// Shadow hint start and width in terminal display cells.
    pub shadow_hint_columns: Option<(usize, usize)>,
    /// Entered-source associations for this exact display, absent during search.
    pub source: Option<Arc<ReadlineSourceProjection>>,
}

/// Editing behavior selected by the product prompt adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadlinePromptMode {
    /// Newline submits the current buffer and Escape follows baseline handling.
    SingleLine,
    /// Newline inserts text, Escape clears a non-empty draft, and vertical
    /// arrows traverse visible rows before prompt history.
    Multiline,
}

/// Product-independent state for one readline prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadlinePromptState {
    /// Editable prompt contents and retained history.
    pub buffer: ReadlineBuffer,
    reverse_search: Option<ReadlineReverseSearch>,
    prompt_body_columns: Option<usize>,
}

/// Incremental reverse-history-search state.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadlineReverseSearch {
    draft: ReadlineDraft,
    query: String,
    matched_index: Option<usize>,
}

impl Default for ReadlinePromptState {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadlinePromptState {
    /// Creates empty prompt state with default history retention.
    pub fn new() -> Self {
        Self {
            buffer: ReadlineBuffer::new(),
            reverse_search: None,
            prompt_body_columns: None,
        }
    }

    /// Records display cells available for a multiline editable body.
    pub fn set_prompt_body_columns(&mut self, columns: usize) {
        self.prompt_body_columns = Some(columns.max(1));
    }

    /// Returns whether incremental reverse search is active.
    pub fn reverse_search_active(&self) -> bool {
        self.reverse_search.is_some()
    }

    /// Clears incremental reverse-search ownership without restoring its saved draft.
    ///
    /// Callers use this after replacing the entire prompt from an external
    /// source, where restoring the pre-search draft would overwrite the new
    /// text. Ordinary Escape handling continues to use the restoring cancel
    /// path.
    pub fn clear_reverse_search(&mut self) {
        self.reverse_search = None;
    }

    /// Renders the active reverse-search line, if any.
    pub fn rendered_reverse_search(&self) -> Option<String> {
        let search = self.reverse_search.as_ref()?;
        let item = search
            .matched_index
            .and_then(|index| self.buffer.structured_history_entry(index))
            .map(|entry| entry.rendered())
            .unwrap_or_default();
        Some(format!("(reverse-i-search'{}'): {item}", search.query))
    }

    /// Returns the cursor column within an active reverse-search line.
    pub fn reverse_search_cursor_column(&self) -> Option<usize> {
        let search = self.reverse_search.as_ref()?;
        Some(
            unicode_width::UnicodeWidthStr::width("(reverse-i-search'")
                .saturating_add(unicode_width::UnicodeWidthStr::width(search.query.as_str())),
        )
    }

    /// Shapes a prompt from the current buffer, a caller-selected prefix, and
    /// an optional provisional insertion. No completion discovery occurs here.
    pub fn render_snapshot(
        &self,
        prefix: &str,
        hint: Option<(usize, &str)>,
    ) -> ReadlinePromptRenderSnapshot {
        if let Some(text) = self.rendered_reverse_search() {
            return ReadlinePromptRenderSnapshot {
                text,
                cursor_column: self.reverse_search_cursor_column().unwrap_or(0),
                shadow_hint_columns: None,
                source: None,
            };
        }
        let hint = hint.filter(|(at, _)| self.buffer.line().is_char_boundary(*at));
        let rendered = hint
            .and_then(|(at, text)| self.buffer.rendered_line_with_insert(at, text))
            .unwrap_or_else(|| self.buffer.rendered_line());
        let prefix_width = UnicodeWidthStr::width(prefix);
        let shadow_hint_columns = hint.map(|(at, text)| {
            (
                prefix_width.saturating_add(self.buffer.rendered_columns_before(at)),
                UnicodeWidthStr::width(text),
            )
        });
        let source = self.buffer.source_projection(hint).map(|mut projection| {
            for span in &mut projection.spans {
                span.display.start += prefix.len();
                span.display.end += prefix.len();
            }
            projection.display.insert_str(0, prefix);
            Arc::new(projection)
        });
        ReadlinePromptRenderSnapshot {
            text: format!("{prefix}{rendered}"),
            cursor_column: prefix_width
                .saturating_add(self.buffer.rendered_columns_before(self.buffer.cursor())),
            shadow_hint_columns,
            source,
        }
    }

    /// Applies reverse-search input before product selector policy runs.
    pub fn apply_reverse_search_input(&mut self, input: &[u8]) -> Result<Option<ReadlineOutcome>> {
        if readline_input_is_ctrl_shift_r(input) {
            return Ok(Some(self.reverse_search_step(true)));
        }
        if readline_input_is_ctrl_r(input) {
            return Ok(Some(self.reverse_search_step(false)));
        }
        if self.reverse_search.is_none() {
            return Ok(None);
        }
        match input {
            b"\r" | b"\n" | b"\r\n" => {
                self.reverse_search = None;
                return Ok(Some(ReadlineOutcome::Edited));
            }
            b"\x03" | b"\x1b" => {
                self.cancel_reverse_search();
                return Ok(Some(ReadlineOutcome::Edited));
            }
            b"\t" => {
                self.reverse_search = None;
                return Ok(Some(ReadlineOutcome::Edited));
            }
            b"\x1b[Z" => return Ok(Some(ReadlineOutcome::Noop)),
            b"\x7f" | b"\x08" => return Ok(Some(self.reverse_search_backspace())),
            b"\x06" | b"\x1b[C" => {
                self.reverse_search = None;
                return Ok(Some(ReadlineOutcome::Edited));
            }
            b"\x1b[A" | b"\x1b[B" | b"\x02" | b"\x1b[D" => {
                self.cancel_reverse_search();
                return Ok(Some(ReadlineOutcome::Edited));
            }
            _ => {}
        }
        if input.iter().any(|byte| byte.is_ascii_control()) {
            return Ok(Some(ReadlineOutcome::Noop));
        }
        let text = std::str::from_utf8(input)
            .map_err(|_| MuxError::invalid_args("readline input is not valid UTF-8 text"))?;
        if text.is_empty() {
            return Ok(Some(ReadlineOutcome::Noop));
        }
        self.ensure_reverse_search();
        if let Some(search) = self.reverse_search.as_mut() {
            search.query.push_str(text);
            search.matched_index = None;
        }
        self.refresh_reverse_search_match();
        Ok(Some(ReadlineOutcome::Edited))
    }

    /// Applies prompt-mode-specific input before baseline readline bindings.
    pub fn apply_mode_input(
        &mut self,
        mode: ReadlinePromptMode,
        input: &[u8],
    ) -> Option<ReadlineOutcome> {
        if mode != ReadlinePromptMode::Multiline {
            return None;
        }
        if input == b"\n" || input == b"\r\n" {
            return Some(
                self.buffer
                    .apply(ReadlineEdit::InsertText("\n".to_string())),
            );
        }
        if input == b"\x1b" {
            if self.buffer.line().is_empty() {
                return Some(ReadlineOutcome::Noop);
            }
            self.buffer.set_line("");
            return Some(ReadlineOutcome::Edited);
        }
        match input {
            b"\x1b[A" | b"\x1bOA" => self.prompt_body_columns.map(|columns| {
                ReadlineOutcome::from(self.buffer.move_visual_row_up_or_history_previous(columns))
            }),
            b"\x1b[B" | b"\x1bOB" => self.prompt_body_columns.map(|columns| {
                ReadlineOutcome::from(self.buffer.move_visual_row_down_or_history_next(columns))
            }),
            _ => None,
        }
    }

    /// Applies baseline readline bindings to the owned buffer.
    pub fn apply_terminal_input(&mut self, input: &[u8]) -> Result<ReadlineOutcome> {
        apply_readline_terminal_input(&mut self.buffer, input)
    }

    fn ensure_reverse_search(&mut self) {
        if self.reverse_search.is_some() {
            return;
        }
        let draft = self.buffer.draft_snapshot();
        let draft_line = ReadlineBuffer::expanded_draft(&draft);
        self.reverse_search = Some(ReadlineReverseSearch {
            query: draft_line.clone(),
            draft,
            matched_index: None,
        });
    }

    fn reverse_search_step(&mut self, forward: bool) -> ReadlineOutcome {
        self.ensure_reverse_search();
        let Some(search) = self.reverse_search.as_ref() else {
            return ReadlineOutcome::Noop;
        };
        let query = search.query.clone();
        let current_match = search
            .matched_index
            .and_then(|index| self.buffer.history().get(index))
            .cloned();
        let next = if forward {
            let mut next = search
                .matched_index
                .and_then(|index| self.buffer.history_substring_match_after(&query, index));
            while next
                .is_some_and(|index| self.buffer.history().get(index) == current_match.as_ref())
            {
                next =
                    next.and_then(|index| self.buffer.history_substring_match_after(&query, index));
            }
            next
        } else {
            let mut next = self.buffer.history_substring_match_before(
                &query,
                search.matched_index.unwrap_or(self.buffer.history().len()),
            );
            while next
                .is_some_and(|index| self.buffer.history().get(index) == current_match.as_ref())
            {
                next = next
                    .and_then(|index| self.buffer.history_substring_match_before(&query, index));
            }
            next
        };
        self.set_reverse_search_match(next)
    }

    fn reverse_search_backspace(&mut self) -> ReadlineOutcome {
        self.ensure_reverse_search();
        if let Some(search) = self.reverse_search.as_mut() {
            if search.query.pop().is_none() {
                return ReadlineOutcome::Noop;
            }
            search.matched_index = None;
        }
        self.refresh_reverse_search_match();
        ReadlineOutcome::Edited
    }

    fn refresh_reverse_search_match(&mut self) {
        let Some(search) = self.reverse_search.as_ref() else {
            return;
        };
        let next = self
            .buffer
            .history_substring_match_before(&search.query, self.buffer.history().len());
        let _ = self.set_reverse_search_match(next);
    }

    fn set_reverse_search_match(&mut self, next: Option<usize>) -> ReadlineOutcome {
        let Some(search) = self.reverse_search.as_mut() else {
            return ReadlineOutcome::Noop;
        };
        if search.matched_index == next {
            return ReadlineOutcome::Noop;
        }
        search.matched_index = next;
        if let Some(index) = next {
            let _ = self.buffer.load_history_search_match(index, &search.draft);
        } else {
            self.buffer.restore_history_search_draft(&search.draft);
        }
        ReadlineOutcome::Edited
    }

    fn cancel_reverse_search(&mut self) {
        let Some(search) = self.reverse_search.take() else {
            return;
        };
        self.buffer.restore_history_search_draft(&search.draft);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies reverse search preserves and restores a draft while cycling
    /// history independently from any product selector implementation.
    #[test]
    fn prompt_state_owns_reverse_search_transitions() {
        let mut state = ReadlinePromptState::new();
        state.buffer.set_history(vec![
            "list files".to_string(),
            "show list sessions".to_string(),
        ]);
        state.buffer.set_line("li");

        assert_eq!(
            state.apply_reverse_search_input(b"\x12").unwrap(),
            Some(ReadlineOutcome::Edited)
        );
        assert_eq!(state.buffer.line(), "show list sessions");
        assert_eq!(
            state.rendered_reverse_search().as_deref(),
            Some("(reverse-i-search'li'): show list sessions")
        );
        assert_eq!(
            state.apply_reverse_search_input(b"\x1b").unwrap(),
            Some(ReadlineOutcome::Edited)
        );
        assert_eq!(state.buffer.line(), "li");
    }

    /// Verifies multiline prompt policy inserts newlines and traverses visible
    /// rows before falling back to retained history.
    #[test]
    fn prompt_state_owns_multiline_input_policy() {
        let mut state = ReadlinePromptState::new();
        state.set_prompt_body_columns(12);
        state
            .buffer
            .set_history(vec!["previous prompt".to_string()]);
        state.buffer.set_line("first line\nsecond line wraps");

        assert_eq!(
            state.apply_mode_input(ReadlinePromptMode::Multiline, b"\x1b[A"),
            Some(ReadlineOutcome::Edited)
        );
        assert_eq!(state.buffer.line(), "first line\nsecond line wraps");
        assert_eq!(
            state.apply_mode_input(ReadlinePromptMode::Multiline, b"\n"),
            Some(ReadlineOutcome::Edited)
        );
        assert!(state.buffer.line().contains('\n'));
    }

    /// Verifies a CRLF paste fragment becomes one editable newline rather than
    /// submitting the draft. Some terminals emit CRLF for unbracketed pasted
    /// text, while a standalone carriage return remains the explicit submit
    /// key for a multiline prompt.
    #[test]
    fn multiline_prompt_inserts_crlf_as_one_newline() {
        let mut state = ReadlinePromptState::new();
        state.buffer.set_line("first");

        assert_eq!(
            state.apply_mode_input(ReadlinePromptMode::Multiline, b"\r\n"),
            Some(ReadlineOutcome::Edited)
        );
        state.buffer.insert_text("second");

        assert_eq!(state.buffer.line(), "first\nsecond");
        assert_eq!(
            state.apply_mode_input(ReadlinePromptMode::Multiline, b"\r"),
            None
        );
    }
}
