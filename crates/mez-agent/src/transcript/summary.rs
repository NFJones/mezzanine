//! Conversation summary helpers.
//!
//! Summaries are derived from decoded entries rather than separate index files
//! so listing reflects the durable transcript contents.

use super::{TranscriptContextEvent, TranscriptEntry, TranscriptRole};

/// Summary of one saved conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    /// Conversation identity.
    pub conversation_id: String,
    /// Number of entries in the conversation.
    pub entries: usize,
    /// Creation time of the first entry.
    pub first_created_at_unix_seconds: u64,
    /// Creation time of the last entry.
    pub last_created_at_unix_seconds: u64,
    /// Last turn id in the conversation.
    pub last_turn_id: String,
    /// Agent id from the last entry.
    pub agent_id: String,
    /// Pane id from the last entry.
    pub pane_id: String,
    /// Saved working directory used by direct resume and the picker column.
    pub directory: Option<String>,
    /// Project identity captured from runtime-owned context, if available.
    pub project_root: Option<String>,
    /// Bounded text from the first user-authored prompt in the conversation.
    pub initial_prompt: Option<String>,
    /// Bounded text from the most recent user-authored prompt in the conversation.
    pub latest_user_prompt: Option<String>,
}

/// Summarizes rows in the supplied order.
pub fn summarize_conversation(entries: Vec<TranscriptEntry>) -> Option<ConversationSummary> {
    let mut summary = ConversationSummaryAccumulator::default();
    for entry in &entries {
        summary.observe(entry);
    }
    summary.finish()
}

/// Derives the canonical summary without retaining the source rows.
/// Callers supply rows in archive order and own validation of the source.
#[derive(Default)]
pub struct ConversationSummaryAccumulator(Option<ConversationSummary>);

impl ConversationSummaryAccumulator {
    /// Updates the retained summary fields from the next row.
    pub fn observe(&mut self, entry: &TranscriptEntry) {
        let summary = self.0.get_or_insert_with(|| ConversationSummary {
            conversation_id: entry.conversation_id.clone(),
            entries: 0,
            first_created_at_unix_seconds: entry.created_at_unix_seconds,
            last_created_at_unix_seconds: 0,
            last_turn_id: String::new(),
            agent_id: String::new(),
            pane_id: String::new(),
            directory: None,
            project_root: None,
            initial_prompt: None,
            latest_user_prompt: None,
        });
        summary.entries = summary.entries.saturating_add(1);
        summary.last_created_at_unix_seconds = entry.created_at_unix_seconds;
        summary.last_turn_id.clone_from(&entry.turn_id);
        summary.agent_id.clone_from(&entry.agent_id);
        summary.pane_id.clone_from(&entry.pane_id);
        if summary.directory.is_none() {
            summary.directory = summary_entry_directory(entry);
        }
        if let Some(content) = transcript_entry_user_content(entry) {
            let preview = bounded_summary_text(&content, 120);
            if summary.initial_prompt.is_none() {
                summary.initial_prompt = Some(preview.clone());
            }
            summary.latest_user_prompt = Some(preview);
        }
    }

    /// Returns the derived summary, or `None` when no rows were observed.
    pub fn finish(self) -> Option<ConversationSummary> {
        self.0
    }
}

/// Returns user-authored text from legacy rows or typed canonical user events.
///
/// Typed events retain chronology occurrence identity while legacy user rows
/// remain readable by existing transcripts and persistence adapters.
pub fn transcript_entry_user_content(entry: &TranscriptEntry) -> Option<String> {
    if entry.role == TranscriptRole::User && !entry.content.trim().is_empty() {
        return Some(entry.content.clone());
    }
    if entry.role != TranscriptRole::System {
        return None;
    }
    match TranscriptContextEvent::from_transcript_content(&entry.content) {
        Some(
            TranscriptContextEvent::UserEvent { content, .. }
            | TranscriptContextEvent::TaskAdmission { content, .. },
        ) if !content.trim().is_empty() => Some(content),
        _ => None,
    }
}

/// Returns the first nonempty working directory from a system row.
fn summary_entry_directory(entry: &TranscriptEntry) -> Option<String> {
    if entry.role != TranscriptRole::System {
        return None;
    }
    entry.content.lines().find_map(|line| {
        let value = line
            .strip_prefix("cwd=")
            .or_else(|| line.strip_prefix("working_directory="))?
            .trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// Collapses whitespace and bounds a conversation prompt preview without
/// splitting UTF-8 code points.
///
/// Callers use this when incrementally maintaining product persistence indexes
/// so sidecars and summaries share the canonical agent transcript projection.
pub fn bounded_summary_text(text: &str, max_chars: usize) -> String {
    let mut preview = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if preview.chars().count() <= max_chars {
        return preview;
    }
    preview = preview.chars().take(max_chars.saturating_sub(1)).collect();
    preview.push('…');
    preview
}
