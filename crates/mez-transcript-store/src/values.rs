//! Saved-session discovery and retention value types.
//!
//! These are pure data contracts shared by the catalog owner and its callers.
//! They carry no authority: a discovered session still needs product-side
//! trust, root selection, and live adoption before it can be resumed.

use mez_agent::AgentConversationKind;
use mez_agent::transcript::ConversationSummary;

/// Saved-session record merged from transcript summary and name metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAgentSession {
    /// Bounded transcript metadata, synthesized for named zero-entry sessions.
    pub summary: ConversationSummary,
    /// User-assigned display name, when present.
    pub name: Option<String>,
    /// Whether the user-assigned name ranks in the picker's preferred partition.
    ///
    /// Catalog readers that do not project the preferred-name rank report the
    /// durable default, and the picker page overwrites this from its own ranked
    /// column so a keyset anchor built from a returned row matches the ordering
    /// expression exactly.
    pub name_preferred: bool,
    /// Bounded persisted mirror of the published agent objective, when cached.
    ///
    /// This is display-only state used to resolve a policy-derived title for
    /// archived and offline conversations. A missing mirror degrades to the
    /// prompt-based rendering rather than failing.
    pub objective_title: Option<String>,
    /// Bounded persisted model-generated display title, when one exists.
    ///
    /// This is display-only state and is used only while the configured title
    /// policy is `generated`. A missing value degrades to the objective-derived
    /// title and then the first prompt, so the row always renders something.
    pub generated_title: Option<String>,
    /// Durable origin classification used by resume discovery filters.
    pub conversation_kind: AgentConversationKind,
    /// Time at which the active payload was archived, when archived.
    pub archived_at_unix_seconds: Option<u64>,
    /// Compressed archive size recorded by the lifecycle transaction.
    pub archive_compressed_bytes: Option<u64>,
    /// Lowercase SHA-256 digest of the installed archive.
    pub archive_sha256: Option<String>,
}

/// Lifecycle partition selected by one saved-session discovery query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "archived discovery is consumed by the dependent archive browser work"
)]
pub enum SavedSessionLifecycleFilter {
    /// Active payload-backed sessions only.
    Active,
    /// Archived sessions only.
    Archived,
}

/// Stable keyset cursor for saved-session catalog ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionCursor {
    /// Preferred-name rank for the named-first picker partition.
    ///
    /// This is the preferred-name rank rather than the presence of a name: a
    /// user-assigned ephemeral name stays a real name but is ranked here with
    /// unnamed rows. The field name and wire shape are unchanged.
    pub named: bool,
    /// Most recent durable activity timestamp.
    pub last_created_at_unix_seconds: u64,
    /// First durable activity timestamp used as a deterministic tie-breaker.
    pub first_created_at_unix_seconds: u64,
    /// Durable conversation identity used as the final ordering key.
    pub conversation_id: String,
}

impl SavedSessionCursor {
    /// Builds the cursor corresponding to one saved-session row.
    pub fn from_session(session: &SavedAgentSession) -> Self {
        Self {
            named: session.name_preferred,
            last_created_at_unix_seconds: session.summary.last_created_at_unix_seconds,
            first_created_at_unix_seconds: session.summary.first_created_at_unix_seconds,
            conversation_id: session.summary.conversation_id.clone(),
        }
    }
}

/// Directional keyset anchor for one bounded saved-session page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedSessionPageAnchor {
    /// Return rows ordered after this cursor.
    After(SavedSessionCursor),
    /// Return rows ordered before this cursor.
    Before(SavedSessionCursor),
    /// Return a page ending with this cursor when the row still matches.
    At(SavedSessionCursor),
    /// Return the final bounded page in picker order.
    Last,
}

/// Indexed filters and bounds for one saved-session page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionQuery {
    /// Active or archived lifecycle partition.
    pub lifecycle: SavedSessionLifecycleFilter,
    /// Optional exact directory scope.
    pub directory: Option<String>,
    /// Optional canonical project identity for the resume picker.
    pub project_root: Option<String>,
    /// Whether delegated child conversations are included.
    pub include_subagents: bool,
    /// Whether rows must contain a latest user prompt.
    pub require_latest_user_prompt: bool,
    /// Optional case-insensitive search across identity and bounded metadata.
    pub search: Option<String>,
    /// Optional forward or backward keyset anchor.
    pub anchor: Option<SavedSessionPageAnchor>,
    /// Maximum rows returned by this query.
    pub limit: usize,
}

/// One bounded page of catalog-backed saved sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionPage {
    /// Rows in named-first picker order.
    pub sessions: Vec<SavedAgentSession>,
}

/// Time-and-count retention policy for active saved conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedSessionRetentionPolicy {
    /// Maximum active payload-backed conversations retained on disk.
    pub max_active_sessions: usize,
    /// Maximum age in days since the latest durable activity.
    pub retention_days: u64,
}

/// One failed deletion observed while enforcing saved-session retention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionRetentionFailure {
    /// Durable conversation identity whose deletion failed.
    pub conversation_id: String,
    /// Secret-safe storage failure diagnostic.
    pub error: String,
}

/// Outcome of one age-before-count active saved-session retention pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedSessionRetentionReport {
    /// Conversations deleted in deterministic oldest-first order.
    pub deleted_conversation_ids: Vec<String>,
    /// Candidate deletions that failed while other independent work continued.
    pub failures: Vec<SavedSessionRetentionFailure>,
}
