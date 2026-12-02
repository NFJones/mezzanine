//! Feed rendered terminal bytes with explicit producer provenance.

use std::{ops::Range, sync::Arc};

use mez_core::presentation::PresentationEntry;
use mez_terminal::{TerminalCopySource, TerminalScreen};

/// A producer-delimited byte range and its paired immutable row provenance.
pub type OwnedSourceRange = (
    Range<usize>,
    PresentationEntry,
    Option<Arc<TerminalCopySource>>,
);

/// A rejected source plan or failed terminal feed, with no installation effect.
#[derive(Debug)]
pub enum PresentationFeedError {
    InvalidUtf8,
    InvalidSourcePlan,
    RejectedSourceScope,
    ParserPanic(String),
}

impl std::fmt::Display for PresentationFeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUtf8 => f.write_str("owned presentation source bytes are not UTF-8"),
            Self::InvalidSourcePlan => f.write_str("invalid complete producer source range plan"),
            Self::RejectedSourceScope => {
                f.write_str("validated producer source scope was rejected")
            }
            Self::ParserPanic(context) => {
                write!(
                    f,
                    "agent terminal presentation feed panicked while {context}"
                )
            }
        }
    }
}

impl std::error::Error for PresentationFeedError {}

type Result<T> = std::result::Result<T, PresentationFeedError>;

/// Contains parser panics without reporting the feed as successful.
pub fn catch_presentation_panic(context: &str, operation: impl FnOnce()) -> Result<()> {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).is_err() {
        return Err(PresentationFeedError::ParserPanic(context.to_owned()));
    }
    Ok(())
}

/// Feeds terminal bytes with the captured continuation gutter.
pub fn feed_screen(
    screen: &mut TerminalScreen,
    bytes: &[u8],
    prefix: &str,
    context: &str,
) -> Result<()> {
    screen.set_wrap_continuation_prefix(prefix);
    catch_presentation_panic(context, || {
        screen.feed(bytes);
    })
}

/// Validates the entire plan before feeding. Gaps remain untagged separators.
pub fn feed_source_ranges(
    screen: &mut TerminalScreen,
    bytes: &[u8],
    ranges: &[OwnedSourceRange],
    prefix: &str,
    context: &str,
) -> Result<()> {
    let text = std::str::from_utf8(bytes).map_err(|_| PresentationFeedError::InvalidUtf8)?;
    let mut offset = 0;
    for (range, entry, source) in ranges {
        if range.start < offset
            || range.end < range.start
            || range.end > bytes.len()
            || !text.is_char_boundary(range.start)
            || !text.is_char_boundary(range.end)
            || !entry.is_valid()
            || source
                .as_ref()
                .is_some_and(|source| source.id.owner() != entry.id)
        {
            return Err(PresentationFeedError::InvalidSourcePlan);
        }
        offset = range.end;
    }
    offset = 0;
    for (range, entry, source) in ranges {
        feed_screen(screen, &bytes[offset..range.start], prefix, context)?;
        let mut accepted = false;
        catch_presentation_panic(context, || {
            accepted = screen.feed_presentation_with_copy_source(
                &bytes[range.clone()],
                entry.clone(),
                source.clone(),
            );
        })?;
        if !accepted {
            return Err(PresentationFeedError::RejectedSourceScope);
        }
        offset = range.end;
    }
    feed_screen(screen, &bytes[offset..], prefix, context)
}
