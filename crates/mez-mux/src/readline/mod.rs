//! Readline-style editing state for multiplexer-owned prompt surfaces.
//!
//! This module owns dependency-neutral text editing, history, collapsed paste,
//! Unicode cursor, and word-boundary behavior. Product selector policy and live
//! prompt I/O remain in the Mezzanine composition crate.

mod buffer;
mod decoder;
mod projection;
mod prompt;
mod selection;

pub use projection::{ReadlineSourceProjection, ReadlineSourceSpan};
pub use selection::{DraftSelectionView, draft_keyboard_endpoint};

pub use buffer::{
    DEFAULT_READLINE_HISTORY_LIMIT, MAX_READLINE_HISTORY_BYTES, MAX_READLINE_HISTORY_ENTRY_BYTES,
    ReadlineBuffer, ReadlineDraft, ReadlineEdit, ReadlineHistoryEntry, ReadlineOutcome,
    ReadlinePasteRange, readline_word_column_range,
};
pub use decoder::{
    READLINE_BRACKETED_PASTE_MAX_BYTES, READLINE_BRACKETED_PASTE_STALE_AFTER,
    ReadlineBracketedPasteRejection, ReadlineDecodedInput, ReadlineTerminalInputDecoder,
    apply_readline_terminal_input, readline_input_is_ctrl_r, readline_input_is_ctrl_shift_r,
    readline_input_is_ctrl_v, readline_paste_bytes,
};
pub use prompt::{ReadlinePromptMode, ReadlinePromptRenderSnapshot, ReadlinePromptState};

#[cfg(test)]
mod tests;
