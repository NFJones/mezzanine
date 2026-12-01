//! Bounded display-text policy for saved-session titles and names.
//!
//! Control characters can emit terminal escapes and Unicode format characters
//! can reorder or hide bounded display text, so both are neutralized or
//! rejected through one shared predicate. The same bound governs derived titles
//! and user-assigned names so the two rules cannot drift apart.

/// Maximum accepted session-title length in Unicode scalar values.
///
/// This mirrors the durable session-name bound so a derived title can never
/// exceed the rules already applied to user-assigned names.
pub const MAX_SESSION_TITLE_CHARS: usize = 80;

/// Bounds one configured title source to a displayed title.
///
/// Control and format characters become spaces, whitespace is collapsed, the
/// value is held to [`MAX_SESSION_TITLE_CHARS`], and an over-long value is
/// truncated at a word boundary. An empty value, or a value made only of
/// neutralized characters, yields no title.
pub fn bound_session_title(value: &str) -> Option<String> {
    let flattened = value
        .chars()
        .map(|character| {
            if is_display_format_character(character) {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let collapsed = flattened.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_title_on_word_boundary(&collapsed))
}

/// Returns whether one character is unusable in a displayed title or name.
///
/// Control characters (Cc) are unusable because they can emit terminal escapes,
/// and Unicode format characters (Cf) are unusable because they reorder or hide
/// bounded display text without being visible themselves: U+202E
/// RIGHT-TO-LEFT OVERRIDE, U+2066 LEFT-TO-RIGHT ISOLATE, and U+200B ZERO WIDTH
/// SPACE all survive a printable-only check. Titles neutralize these characters
/// and session-name validation rejects them, from this one shared predicate, so
/// the two bounds cannot drift apart.
pub fn is_display_format_character(character: char) -> bool {
    character.is_control() || is_unicode_format_character(character)
}

/// Returns whether one character belongs to the Unicode Cf category.
///
/// Rust exposes only the Cc predicate, so the Cf ranges are listed explicitly.
fn is_unicode_format_character(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

/// Truncates one collapsed title at the last word boundary within the bound.
fn truncate_title_on_word_boundary(value: &str) -> String {
    let mut characters = value.chars();
    let head = characters
        .by_ref()
        .take(MAX_SESSION_TITLE_CHARS)
        .collect::<String>();
    if characters.next().is_none() {
        return head;
    }
    match head.rfind(' ') {
        Some(boundary) if boundary > 0 => head[..boundary].trim_end().to_string(),
        _ => head.trim_end().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_SESSION_TITLE_CHARS, bound_session_title, is_display_format_character};

    /// Bounded titles collapse whitespace and truncate on a word boundary.
    #[test]
    fn bound_session_title_collapses_and_truncates() {
        assert_eq!(bound_session_title("  a   b  "), Some("a b".to_string()));
        let long = "word ".repeat(40);
        let bounded = bound_session_title(&long).unwrap();
        assert!(bounded.chars().count() <= MAX_SESSION_TITLE_CHARS);
        assert!(!bounded.ends_with(' '));
    }

    /// Neutralized-only input yields no title instead of an empty one.
    #[test]
    fn bound_session_title_rejects_neutralized_only_input() {
        assert_eq!(bound_session_title("\u{200b}\u{202e}"), None);
        assert_eq!(bound_session_title(""), None);
    }

    /// Control and format characters are unusable in displayed text.
    #[test]
    fn display_format_predicate_covers_control_and_format_characters() {
        assert!(is_display_format_character('\u{0007}'));
        assert!(is_display_format_character('\u{202e}'));
        assert!(!is_display_format_character('a'));
    }
}
