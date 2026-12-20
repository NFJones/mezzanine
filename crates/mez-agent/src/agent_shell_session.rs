//! Provider-independent agent-shell session state and display policy.
//!
//! This module owns the agent session boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details. Logical
//! sequence frontiers and active raw replay counts are independent: compaction
//! changes the latter, admitted appends advance both, and restoration installs a
//! checked pair without deriving sequence identity from provider block counts.
//! Native navigation intent is runtime-only, belongs to an exact pane and
//! conversation, and stays separate from observed pane-process cwd and grants.

use std::collections::BTreeMap;

use crate::{
    AgentShellMcpServerSummary, AgentShellMcpSummary, AgentShellPermissionSummary,
    AgentShellSessionError, AgentShellSessionResult, AllowedActionSet, baseline_slash_commands,
    validate_agent_shell_required,
};

// Agent shell sessions, stores, and shell display helpers.

/// Logical transcript sequence frontier and its separately retained raw row count.
/// Both include admitted pending appends; neither counts provider context blocks.
/// Compaction changes only the raw count, while checked archive restoration
/// supplies the logical frontier independently of the compacted prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgentTranscriptPosition {
    /// Greatest logical sequence owned by this binding, including queued rows.
    pub logical_high_water: u64,
    /// Number of rows retained in the raw tail, including typed/control rows.
    pub active_raw_entries: u64,
}

impl AgentTranscriptPosition {
    /// Creates a position for a fresh uncompacted contiguous transcript.
    pub const fn uncompacted(entries: u64) -> Self {
        Self {
            logical_high_water: entries,
            active_raw_entries: entries,
        }
    }

    /// Validates that a raw tail cannot exceed its logical sequence frontier.
    pub fn validate(self) -> AgentShellSessionResult<Self> {
        if self.active_raw_entries > self.logical_high_water {
            return Err(AgentShellSessionError::invalid_args(
                "active transcript count exceeds logical high-water",
            ));
        }
        Ok(self)
    }
}

/// Carries Agent Shell Visibility state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentShellVisibility {
    /// Represents the Hidden case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Hidden,
    /// Represents the Visible case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Visible,
    /// Represents the Hide Pending Task Completion case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    HidePendingTaskCompletion,
}

/// Carries Agent Log Level state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentLogLevel {
    /// Represents the Normal case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Normal,
    /// Represents the Verbose case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Verbose,
    /// Represents the Debug case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Debug,
    /// Represents the Trace case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Trace,
}

impl AgentLogLevel {
    /// Runs the as str operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn as_str(self) -> &'static str {
        match self {
            AgentLogLevel::Normal => "normal",
            AgentLogLevel::Verbose => "verbose",
            AgentLogLevel::Debug => "debug",
            AgentLogLevel::Trace => "trace",
        }
    }

    /// Runs the parse operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "normal" | "default" | "info" | "off" => Some(AgentLogLevel::Normal),
            "verbose" => Some(AgentLogLevel::Verbose),
            "debug" => Some(AgentLogLevel::Debug),
            "trace" => Some(AgentLogLevel::Trace),
            _ => None,
        }
    }

    /// Runs the shows verbose status operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn shows_verbose_status(self) -> bool {
        matches!(
            self,
            AgentLogLevel::Verbose | AgentLogLevel::Debug | AgentLogLevel::Trace
        )
    }

    /// Runs the shows thinking operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn shows_thinking(self) -> bool {
        true
    }

    /// Runs the shows debug operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn shows_debug(self) -> bool {
        matches!(self, AgentLogLevel::Debug | AgentLogLevel::Trace)
    }

    /// Runs the shows trace operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn shows_trace(self) -> bool {
        self == AgentLogLevel::Trace
    }

    /// Runs the shows shell view operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn shows_shell_view(self) -> bool {
        matches!(self, AgentLogLevel::Verbose | AgentLogLevel::Trace)
    }
}

/// Classifies the durable origin of an agent conversation.
///
/// Conversation kind is independent of ephemeral runtime attempts: both root
/// and subagent conversations may be durable, while loop-owned attempts remain
/// excluded from persistence through the separate `ephemeral` flag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgentConversationKind {
    /// User-owned root conversation shown by default in resume discovery.
    #[default]
    Root,
    /// Durable delegated child conversation hidden from default discovery.
    Subagent,
}

/// Runtime-only evidence of a genuinely fresh native conversation constructor.
/// Default and generic restore carry no birth evidence; labels, turn triggers
/// and decoded metadata cannot recreate it. Exact rollback clones preserve it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentConversationBirth(Option<(String, crate::messaging::MessageNativeIncarnation)>);

impl AgentConversationBirth {
    /// Checks the original conversation and actual native binding together.
    /// This evidence classifies accounting creation, never execution authority.
    pub fn matches(
        &self,
        conversation: &str,
        native: &crate::messaging::MessageNativeIncarnation,
    ) -> bool {
        self.0.as_ref().is_some_and(|(original, incarnation)| {
            original == conversation && incarnation == native
        })
    }
}

/// Carries Agent Shell Session state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentShellSession {
    /// Stores the session id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub session_id: String,
    /// Actual native application binding, independent of reusable pane and
    /// conversation labels. Exact rollback clones preserve it; independent
    /// bindings create a new value. Generic checkpoint restore cannot revive it.
    pub native_message_incarnation: crate::messaging::MessageNativeIncarnation,
    /// Constructor-only accounting birth witness. Never serialized or inferred
    /// from restored conversation kind, transcript count or supplied identity.
    pub budget_conversation_birth: AgentConversationBirth,
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pane_id: String,
    /// Runtime-only native navigation intent, distinct from pane-process cwd.
    /// Exact pane and conversation identities must match before this value is used;
    /// durable snapshot/session codecs do not persist or restore this intent.
    pub native_working_directory: Option<crate::AgentNativeWorkingDirectory>,
    /// Trusted project membership captured when the runtime first binds this
    /// conversation to a canonical project root.
    ///
    /// The value remains stable for the conversation even if the pane later
    /// changes directories. Runtime code, rather than model or transport data,
    /// assigns it.
    pub project_scope: Option<crate::messaging::ProjectMembership>,
    /// Durable origin classification for this conversation.
    pub conversation_kind: AgentConversationKind,
    /// Conversation-owned primary identity, independent of child delegation lineage.
    pub display_name: Option<String>,
    /// Stores the prompt-cache lineage id value for this data structure.
    ///
    /// The lineage remains stable across resume or inherited fork flows so
    /// provider prompt caching can continue from the same observed prefix even
    /// when the runtime conversation or session id changes.
    pub prompt_cache_lineage_id: String,
    /// Stores the visibility value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub visibility: AgentShellVisibility,
    /// Stores the running turn id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub running_turn_id: Option<String>,
    /// Active raw-tail row count, including admitted pending and control rows.
    /// This is neither the full archive/display count nor a sequence frontier;
    /// selective summaries may replace model blocks without deleting these rows.
    pub transcript_entries: u64,
    /// Logical sequence frontier, independent of the retained raw replay count.
    /// Reconstructed from checked archive state on resume/restart, not persisted
    /// as another authority or inferred from a compaction boundary plus a count.
    pub transcript_high_water: u64,
    /// Stores the log level value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub log_level: AgentLogLevel,
    /// Stores the session directive value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub directive: Option<String>,
    /// Immutable executable action schema captured for this session.
    ///
    /// The product captures the configured surface at the session boundary and
    /// reuses this complete schema-bearing value for every ordinary provider
    /// request. Runtime availability remains a separate live validation gate.
    pub allowed_actions: Option<AllowedActionSet>,
    /// Whether this pane binding is temporary runtime-only state.
    ///
    /// Ephemeral conversations are used by loop-owned fork attempts. They may
    /// receive live model context and terminal output, but must not be saved as
    /// resumable agent sessions or checkpointed as active pane bindings.
    pub ephemeral: bool,
    /// Durable conversation whose transcript should seed an ephemeral turn.
    pub ephemeral_transcript_source_conversation_id: Option<String>,
    /// Number of durable source transcript entries available for ephemeral context.
    pub ephemeral_transcript_source_entries: u64,
}

/// Persistence policy for one pane conversation binding.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentShellConversationPersistence {
    /// Whether this binding is runtime-only.
    ephemeral: bool,
    /// Durable origin classification retained independently of persistence.
    conversation_kind: AgentConversationKind,
    /// Durable conversation id used to seed ephemeral transcript context.
    transcript_source_conversation_id: Option<String>,
    /// Number of durable transcript entries available from the source.
    transcript_source_entries: u64,
}

impl AgentShellConversationPersistence {
    /// Builds the policy for a durable, resumable pane conversation binding.
    fn durable(conversation_kind: AgentConversationKind) -> Self {
        Self {
            ephemeral: false,
            conversation_kind,
            transcript_source_conversation_id: None,
            transcript_source_entries: 0,
        }
    }

    /// Builds the policy for a runtime-only conversation binding.
    fn ephemeral(
        transcript_source_conversation_id: Option<String>,
        transcript_source_entries: u64,
    ) -> Self {
        Self {
            ephemeral: true,
            conversation_kind: AgentConversationKind::Root,
            transcript_source_conversation_id,
            transcript_source_entries,
        }
    }
}

/// Carries Agent Shell Store state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentShellStore {
    /// Stores the sessions by pane value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) sessions_by_pane: BTreeMap<String, AgentShellSession>,
}

impl AgentShellStore {
    /// Runs the ensure session operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn ensure_session(
        &mut self,
        pane_id: impl Into<String>,
    ) -> AgentShellSessionResult<&mut AgentShellSession> {
        let pane_id = pane_id.into();
        validate_agent_shell_required("pane id", &pane_id)?;
        if !self.sessions_by_pane.contains_key(&pane_id) {
            let session_id = new_agent_session_uuid();
            let native_message_incarnation = crate::messaging::MessageNativeIncarnation::default();
            self.sessions_by_pane.insert(
                pane_id.clone(),
                AgentShellSession {
                    budget_conversation_birth: AgentConversationBirth(Some((
                        session_id.clone(),
                        native_message_incarnation.clone(),
                    ))),
                    session_id,
                    native_message_incarnation,
                    pane_id: pane_id.clone(),
                    native_working_directory: None,
                    project_scope: None,
                    conversation_kind: AgentConversationKind::Root,
                    display_name: None,
                    prompt_cache_lineage_id: new_agent_session_uuid(),
                    visibility: AgentShellVisibility::Hidden,
                    running_turn_id: None,
                    transcript_entries: 0,
                    transcript_high_water: 0,
                    log_level: AgentLogLevel::Normal,
                    directive: None,
                    allowed_actions: None,
                    ephemeral: false,
                    ephemeral_transcript_source_conversation_id: None,
                    ephemeral_transcript_source_entries: 0,
                },
            );
        }
        self.session_mut(&pane_id)
    }

    /// Runs the enter or resume operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn enter_or_resume(
        &mut self,
        pane_id: impl Into<String>,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let pane_id = pane_id.into();
        let session = self.ensure_session(pane_id)?;
        session.visibility = AgentShellVisibility::Visible;
        Ok(session)
    }

    /// Runs the request exit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn request_exit(&mut self, pane_id: &str) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.visibility = AgentShellVisibility::Hidden;
        Ok(session)
    }

    /// Requests that an agent shell hide as soon as its active turn completes.
    ///
    /// # Parameters
    /// - `pane_id`: The pane-local agent shell session to hide after stopping.
    pub fn request_hide_pending_task_completion(
        &mut self,
        pane_id: &str,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.visibility = AgentShellVisibility::HidePendingTaskCompletion;
        Ok(session)
    }

    /// Runs the start turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn start_turn(
        &mut self,
        pane_id: &str,
        turn_id: impl Into<String>,
    ) -> AgentShellSessionResult<()> {
        let turn_id = turn_id.into();
        validate_agent_shell_required("turn id", &turn_id)?;
        let session = self.session_mut(pane_id)?;
        if session.running_turn_id.is_some() {
            return Err(AgentShellSessionError::conflict(
                "agent shell session already has a running turn",
            ));
        }
        session.running_turn_id = Some(turn_id);
        Ok(())
    }

    /// Captures the configured executable action schema once for this session.
    ///
    /// Existing sessions retain their original complete schema, including
    /// product-provided spawn sizing metadata, when configuration reloads.
    pub fn capture_allowed_actions(
        &mut self,
        pane_id: &str,
        allowed_actions: AllowedActionSet,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        if session.allowed_actions.is_none() {
            session.allowed_actions = Some(allowed_actions);
        }
        Ok(session)
    }

    /// Replaces the executable action schema for an explicitly restored session.
    ///
    /// Conversation restoration owns the replacement boundary, so it may
    /// reinstate a durable catalog after an ephemeral binding cleared it.
    pub fn restore_allowed_actions(
        &mut self,
        pane_id: &str,
        allowed_actions: AllowedActionSet,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.allowed_actions = Some(allowed_actions);
        Ok(session)
    }

    /// Clears a catalog captured by an uncommitted runtime configuration change.
    ///
    /// The runtime uses this only to roll back a failed pre-application
    /// checkpoint. Ordinary session restoration must use
    /// [`Self::restore_allowed_actions`] so durable catalogs cannot be replaced
    /// accidentally.
    pub fn clear_allowed_actions(
        &mut self,
        pane_id: &str,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.allowed_actions = None;
        Ok(session)
    }

    /// Runs the finish turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn finish_turn(
        &mut self,
        pane_id: &str,
        turn_id: &str,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        if session.running_turn_id.as_deref() != Some(turn_id) {
            return Err(AgentShellSessionError::invalid_args(
                "finished turn does not match running agent shell turn",
            ));
        }
        session.running_turn_id = None;
        if session.visibility == AgentShellVisibility::HidePendingTaskCompletion {
            session.visibility = AgentShellVisibility::Hidden;
        }
        Ok(session)
    }

    /// Records a count-only increment when the caller owns a contiguous lane.
    /// Callers observing assigned rows use `record_transcript_append` so unseen
    /// intervening writers cannot be mistaken for a shorter sequence frontier.
    ///
    /// These counters describe admitted transcript rows rather than completed
    /// turns or confirmed durability. A known contiguous increment advances
    /// both domains; compaction may retain a smaller exact raw suffix.
    pub fn record_transcript_entries(
        &mut self,
        pane_id: &str,
        entries: usize,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.transcript_entries = session
            .transcript_entries
            .saturating_add(u64::try_from(entries).unwrap_or(u64::MAX));
        session.transcript_high_water = session
            .transcript_high_water
            .saturating_add(u64::try_from(entries).unwrap_or(u64::MAX));
        Ok(session)
    }

    /// Observes a caller-qualified contiguous append at its assigned sequences.
    /// Intervening rows from another writer advance both the logical frontier
    /// and physical raw window. Overlapping retries count only the new suffix.
    /// The caller owns row-content/admission validation; this method performs
    /// no I/O. An absent pane, foreign conversation, invalid sequence span or
    /// impossible existing position fails before either counter changes.
    pub fn record_transcript_append(
        &mut self,
        pane_id: &str,
        entries: &[crate::transcript::TranscriptEntry],
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        AgentTranscriptPosition {
            logical_high_water: session.transcript_high_water,
            active_raw_entries: session.transcript_entries,
        }
        .validate()?;
        if entries
            .iter()
            .any(|entry| entry.sequence == 0 || entry.conversation_id != session.session_id)
            || entries
                .windows(2)
                .any(|pair| pair[0].sequence.checked_add(1) != Some(pair[1].sequence))
        {
            return Err(AgentShellSessionError::invalid_args(
                "transcript append does not match its conversation or contiguous sequence span",
            ));
        }
        let high_water = entries
            .last()
            .map_or(session.transcript_high_water, |entry| entry.sequence)
            .max(session.transcript_high_water);
        let added = high_water - session.transcript_high_water;
        // The validated raw count is at most the old frontier, so this sum is
        // bounded by the new frontier even when the latter is u64::MAX.
        session.transcript_entries += added;
        session.transcript_high_water = high_water;
        Ok(session)
    }

    /// Installs a checked logical frontier and raw-tail count atomically.
    /// Returns an error for an absent pane or an impossible raw count. This
    /// operation does not write history, allocate sequences, or change owners.
    pub fn restore_transcript_position(
        &mut self,
        pane_id: &str,
        position: AgentTranscriptPosition,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let position = position.validate()?;
        let session = self.session_mut(pane_id)?;
        session.transcript_entries = position.active_raw_entries;
        session.transcript_high_water = position.logical_high_water;
        Ok(session)
    }

    /// Removes and returns the agent shell session for a pane that has left the
    /// runtime layout.
    ///
    /// Closing panes must drop their prompt/session state so later pane ids,
    /// agent listings, and snapshot capture do not retain a stale agent shell
    /// for a pane the user can no longer inspect.
    pub fn remove_session(&mut self, pane_id: &str) -> Option<AgentShellSession> {
        self.sessions_by_pane.remove(pane_id)
    }

    /// Replaces one pane's complete shell-session state during transactional rollback.
    ///
    /// The restored value must belong to the same pane so conversation failure
    /// recovery cannot move session state across pane identities.
    pub fn restore_session(
        &mut self,
        pane_id: &str,
        session: AgentShellSession,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        validate_agent_shell_required("pane id", pane_id)?;
        if session.pane_id != pane_id {
            return Err(AgentShellSessionError::invalid_args(
                "restored agent shell session belongs to a different pane",
            ));
        }
        self.sessions_by_pane.insert(pane_id.to_string(), session);
        self.get(pane_id).ok_or_else(|| {
            AgentShellSessionError::invalid_state("restored agent shell session was not retained")
        })
    }

    /// Retains a bounded count of recent transcript entries for raw replay.
    ///
    /// The transcript file remains append-only; this method only moves the
    /// model-facing replay boundary so older transcript content is represented
    /// by compact memory while the recent tail stays exact for follow-up
    /// references.
    pub fn retain_recent_transcript_entries(
        &mut self,
        pane_id: &str,
        entries: u64,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.transcript_entries = entries;
        Ok(session)
    }

    /// Runs the bind conversation operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn bind_conversation(
        &mut self,
        pane_id: &str,
        conversation_id: impl Into<String>,
        transcript_entries: u64,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        self.bind_conversation_with_lineage(pane_id, conversation_id, transcript_entries, None)
    }

    /// Binds a pane to one conversation while optionally overriding prompt-cache
    /// lineage for inherited fork or restore flows.
    pub fn bind_conversation_with_lineage(
        &mut self,
        pane_id: &str,
        conversation_id: impl Into<String>,
        transcript_entries: u64,
        prompt_cache_lineage_id: Option<String>,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        self.bind_conversation_with_lineage_and_persistence(
            pane_id,
            conversation_id,
            transcript_entries,
            prompt_cache_lineage_id,
            AgentShellConversationPersistence::durable(AgentConversationKind::Root),
        )
    }

    /// Restores a durable conversation while preserving one known running turn.
    ///
    /// Runtime-managed routed loops temporarily bind their invoking pane to an
    /// ephemeral attempt before transferring execution to a worker. The
    /// blocked parent turn remains the shell owner for final presentation, so
    /// restoration must preserve that exact turn id while replacing only the
    /// conversation binding. Any missing or different running turn is rejected
    /// to prevent callers from orphaning unrelated provider work.
    ///
    /// # Parameters
    /// - `pane_id`: Pane whose managed parent turn owns the shell session.
    /// - `expected_running_turn_id`: Exact routed parent turn that must remain bound.
    /// - `conversation_id`: Durable parent conversation to restore.
    /// - `position`: Independently captured parent frontier and raw replay count.
    /// - `prompt_cache_lineage_id`: Optional lineage captured before the attempt.
    ///
    /// # Errors
    /// Returns an error when identifiers are empty, the pane session is absent,
    /// or a different (or no) running turn owns the pane.
    pub fn restore_conversation_for_running_turn_with_lineage(
        &mut self,
        pane_id: &str,
        expected_running_turn_id: &str,
        conversation_id: impl Into<String>,
        position: AgentTranscriptPosition,
        prompt_cache_lineage_id: Option<String>,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        validate_agent_shell_required("running turn id", expected_running_turn_id)?;
        let conversation_id = conversation_id.into();
        validate_agent_shell_required("conversation id", &conversation_id)?;
        if let Some(lineage_id) = prompt_cache_lineage_id.as_deref() {
            validate_agent_shell_required("prompt cache lineage id", lineage_id)?;
        }
        let position = position.validate()?;
        let session = self.session_mut(pane_id)?;
        if session.running_turn_id.as_deref() != Some(expected_running_turn_id) {
            return Err(AgentShellSessionError::conflict(
                "cannot restore a running conversation for a different turn",
            ));
        }
        session.session_id = conversation_id;
        if let Some(lineage_id) = prompt_cache_lineage_id {
            session.prompt_cache_lineage_id = lineage_id;
        }
        session.transcript_entries = position.active_raw_entries;
        session.transcript_high_water = position.logical_high_water;
        session.conversation_kind = AgentConversationKind::Root;
        session.ephemeral = false;
        session.ephemeral_transcript_source_conversation_id = None;
        session.ephemeral_transcript_source_entries = 0;
        session.visibility = AgentShellVisibility::Visible;
        Ok(session)
    }

    /// Binds a pane to one durable delegated child conversation.
    ///
    /// Subagent conversations persist transcripts and presentation history but
    /// retain a distinct origin so default resume discovery and active-pane
    /// checkpoint restoration can exclude them independently.
    pub fn bind_subagent_conversation_with_lineage(
        &mut self,
        pane_id: &str,
        conversation_id: impl Into<String>,
        transcript_entries: u64,
        prompt_cache_lineage_id: Option<String>,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        self.bind_conversation_with_lineage_and_persistence(
            pane_id,
            conversation_id,
            transcript_entries,
            prompt_cache_lineage_id,
            AgentShellConversationPersistence::durable(AgentConversationKind::Subagent),
        )
    }

    /// Binds a pane to one runtime-only conversation while optionally
    /// inheriting prompt-cache lineage from its parent.
    ///
    /// Ephemeral bindings are intentionally excluded from durable transcript
    /// and active-session metadata persistence. They are suitable for
    /// throw-away loop attempts whose visible parent conversation should remain
    /// the resumable session.
    pub fn bind_ephemeral_conversation_with_lineage(
        &mut self,
        pane_id: &str,
        conversation_id: impl Into<String>,
        transcript_entries: u64,
        prompt_cache_lineage_id: Option<String>,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        self.bind_ephemeral_conversation_with_lineage_and_transcript_source(
            pane_id,
            conversation_id,
            transcript_entries,
            prompt_cache_lineage_id,
            None,
            0,
        )
    }

    /// Binds a pane to a runtime-only conversation seeded from a durable source
    /// transcript.
    pub fn bind_ephemeral_conversation_with_lineage_and_transcript_source(
        &mut self,
        pane_id: &str,
        conversation_id: impl Into<String>,
        transcript_entries: u64,
        prompt_cache_lineage_id: Option<String>,
        transcript_source_conversation_id: Option<String>,
        transcript_source_entries: u64,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        self.bind_conversation_with_lineage_and_persistence(
            pane_id,
            conversation_id,
            transcript_entries,
            prompt_cache_lineage_id,
            AgentShellConversationPersistence::ephemeral(
                transcript_source_conversation_id,
                transcript_source_entries,
            ),
        )
    }

    /// Binds a pane to one conversation and records whether the binding is
    /// durable or runtime-only.
    fn bind_conversation_with_lineage_and_persistence(
        &mut self,
        pane_id: &str,
        conversation_id: impl Into<String>,
        transcript_entries: u64,
        prompt_cache_lineage_id: Option<String>,
        persistence: AgentShellConversationPersistence,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let conversation_id = conversation_id.into();
        validate_agent_shell_required("conversation id", &conversation_id)?;
        if let Some(source_conversation_id) = persistence.transcript_source_conversation_id.as_ref()
        {
            validate_agent_shell_required(
                "transcript source conversation id",
                source_conversation_id,
            )?;
        }
        if let Some(lineage) = prompt_cache_lineage_id.as_deref() {
            validate_agent_shell_required("prompt cache lineage id", lineage)?;
        }
        let session = self.session_mut(pane_id)?;
        if session.running_turn_id.is_some() {
            return Err(AgentShellSessionError::conflict(
                "cannot switch conversations while an agent turn is running",
            ));
        }
        session.session_id = conversation_id;
        session.budget_conversation_birth = Default::default();
        if !persistence.ephemeral {
            session.native_message_incarnation = Default::default();
        }
        session.allowed_actions = None;
        session.display_name = None;
        if let Some(lineage_id) = prompt_cache_lineage_id {
            validate_agent_shell_required("prompt cache lineage id", &lineage_id)?;
            session.prompt_cache_lineage_id = lineage_id;
        }
        session.transcript_entries = transcript_entries;
        session.transcript_high_water = transcript_entries;
        session.conversation_kind = persistence.conversation_kind;
        session.ephemeral = persistence.ephemeral;
        // A durable root binding begins a distinct conversation whose trusted
        // membership must be discovered again by the runtime. Ephemeral work
        // is an owning-turn implementation detail and retains its parent
        // audience while it is later restored.
        if !persistence.ephemeral && persistence.conversation_kind == AgentConversationKind::Root {
            session.project_scope = None;
        }
        session.ephemeral_transcript_source_conversation_id = if persistence.ephemeral {
            persistence.transcript_source_conversation_id
        } else {
            None
        };
        session.ephemeral_transcript_source_entries = if persistence.ephemeral {
            persistence.transcript_source_entries
        } else {
            0
        };
        session.visibility = AgentShellVisibility::Visible;
        Ok(session)
    }

    /// Starts a cache epoch for the exact bound conversation, including while
    /// its turn is running. A replaced binding is rejected without mutation.
    pub fn set_prompt_cache_lineage_for_conversation(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        lineage: String,
    ) -> AgentShellSessionResult<()> {
        validate_agent_shell_required("prompt cache lineage", &lineage)?;
        let session = self.session_mut(pane_id)?;
        if session.session_id != conversation_id {
            return Err(AgentShellSessionError::conflict(
                "prompt cache lineage conversation changed",
            ));
        }
        session.prompt_cache_lineage_id = lineage;
        Ok(())
    }

    /// Runs the set log level operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn set_log_level(
        &mut self,
        pane_id: &str,
        level: AgentLogLevel,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.log_level = level;
        Ok(session)
    }

    /// Sets or clears the pane-local session directive.
    ///
    /// # Parameters
    /// - `pane_id`: The pane owning the agent shell session.
    /// - `directive`: The optional directive text appended to developer
    ///   instructions for future turns.
    pub fn set_directive(
        &mut self,
        pane_id: &str,
        directive: Option<String>,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        if let Some(text) = directive.as_deref() {
            validate_agent_shell_required("directive", text)?;
        }
        let session = self.session_mut(pane_id)?;
        session.directive = directive;
        Ok(session)
    }

    /// Starts a fresh visible conversation for a pane with no transcript entries.
    ///
    /// The command refuses to switch away from a pane that still has a running
    /// turn so the caller cannot orphan active provider, scheduler, or shell
    /// work under an unreferenced conversation id.
    pub fn start_new_conversation(
        &mut self,
        pane_id: &str,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        validate_agent_shell_required("pane id", pane_id)?;
        let log_level = self
            .sessions_by_pane
            .get(pane_id)
            .map(|session| session.log_level)
            .unwrap_or(AgentLogLevel::Normal);
        if let Some(session) = self.sessions_by_pane.get(pane_id)
            && session.running_turn_id.is_some()
        {
            return Err(AgentShellSessionError::conflict(
                "cannot start a new conversation while an agent turn is running",
            ));
        }
        let session_id = new_agent_session_uuid();
        let native_message_incarnation = crate::messaging::MessageNativeIncarnation::default();
        self.sessions_by_pane.insert(
            pane_id.to_string(),
            AgentShellSession {
                budget_conversation_birth: AgentConversationBirth(Some((
                    session_id.clone(),
                    native_message_incarnation.clone(),
                ))),
                session_id,
                native_message_incarnation,
                pane_id: pane_id.to_string(),
                native_working_directory: None,
                project_scope: None,
                conversation_kind: AgentConversationKind::Root,
                display_name: None,
                prompt_cache_lineage_id: new_agent_session_uuid(),
                visibility: AgentShellVisibility::Visible,
                running_turn_id: None,
                transcript_entries: 0,
                transcript_high_water: 0,
                log_level,
                directive: None,
                allowed_actions: None,
                ephemeral: false,
                ephemeral_transcript_source_conversation_id: None,
                ephemeral_transcript_source_entries: 0,
            },
        );
        self.get(pane_id).ok_or_else(|| {
            AgentShellSessionError::invalid_state("new agent shell conversation was not retained")
        })
    }

    /// Runs the get operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn get(&self, pane_id: &str) -> Option<&AgentShellSession> {
        self.sessions_by_pane.get(pane_id)
    }

    /// Captures trusted project membership for a session that has not yet
    /// received one.
    ///
    /// Once recorded, the value is intentionally immutable for the current
    /// conversation so later pane directory changes cannot alter MMP routing.
    pub fn capture_project_scope(
        &mut self,
        pane_id: &str,
        project_scope: crate::messaging::ProjectMembership,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        if session.project_scope.is_none() {
            session.project_scope = Some(project_scope);
        }
        Ok(session)
    }

    /// Installs membership supplied by a trusted lifecycle owner.
    ///
    /// Restore and child creation derive this value from durable metadata or
    /// the parent session rather than a transient pane working directory.
    pub fn install_project_scope(
        &mut self,
        pane_id: &str,
        project_scope: crate::messaging::ProjectMembership,
    ) -> AgentShellSessionResult<&AgentShellSession> {
        let session = self.session_mut(pane_id)?;
        session.project_scope = Some(project_scope);
        Ok(session)
    }

    /// Runs the sessions operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn sessions(&self) -> impl Iterator<Item = &AgentShellSession> {
        self.sessions_by_pane.values()
    }

    /// Runs the session mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn session_mut(
        &mut self,
        pane_id: &str,
    ) -> AgentShellSessionResult<&mut AgentShellSession> {
        self.sessions_by_pane.get_mut(pane_id).ok_or_else(|| {
            AgentShellSessionError::not_found("agent shell session not found for pane")
        })
    }
}

/// Runs the new agent session uuid operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn new_agent_session_uuid() -> String {
    let mut bytes: [u8; 16] = rand::random();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Runs the agent shell help display operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn agent_shell_help_display() -> String {
    let mut specs = baseline_slash_commands();
    specs.sort_by(|left, right| {
        agent_shell_command_category(left.name)
            .cmp(agent_shell_command_category(right.name))
            .then_with(|| left.name.cmp(right.name))
    });
    let mut lines = vec![
        "# Agent shell commands".to_string(),
        String::new(),
        "Commands run inside the pane-local agent shell.".to_string(),
        String::new(),
        "| Category | Command | Description |".to_string(),
        "| --- | --- | --- |".to_string(),
    ];
    let mut current_category = "";
    for spec in specs {
        let category = agent_shell_command_category(spec.name);
        if category != current_category {
            lines.push(format!(
                "| {} |  |  |",
                agent_shell_help_title_case(category)
            ));
            current_category = category;
        }
        let aliases = agent_shell_help_alias_suffix(spec.aliases);
        let name = format!("/{}{}", spec.name, aliases);
        lines.push(format!(
            "|  | `{name}` | {} |",
            agent_shell_command_description(spec.name)
        ));
    }
    lines.join("\n")
}

/// Returns a display heading for one lower-case agent-shell help category.
fn agent_shell_help_title_case(category: &str) -> String {
    category
        .split_whitespace()
        .enumerate()
        .map(|(index, word)| {
            if index > 0 {
                return word.to_string();
            }
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the help category for one slash command.
fn agent_shell_command_category(name: &str) -> &'static str {
    match name {
        "copy"
        | "copy-context"
        | "copy-patches"
        | "copy-trace-log"
        | "debug-config"
        | "list-modified-files" => "copy and diagnostics",
        "approval"
        | "approve"
        | "auth-status"
        | "plan"
        | "routing"
        | "init"
        | "latency"
        | "log-level"
        | "memory"
        | "context-doc"
        | "directive"
        | "model"
        | "compaction-mode"
        | "permissions"
        | "personality"
        | "list-personalities"
        | "refresh-provider-info"
        | "sandbox" => "configuration",
        "help" | "list-agents" | "list-macros" | "list-mcp" | "list-skills" => "discovery",
        _ => "work control",
    }
}

/// Formats aliases for one slash-command help row.
fn agent_shell_help_alias_suffix(aliases: &[&str]) -> String {
    if aliases.is_empty() {
        String::new()
    } else {
        format!(" ({})", aliases.join(", "))
    }
}

/// Returns the human-readable description for one slash command.
fn agent_shell_command_description(name: &str) -> &'static str {
    match name {
        "help" => "show this command guide.",
        "permissions" => {
            "inspect pane-subtree preset/approval fields and session-scoped rules/bypass."
        }
        "approval" => {
            "inspect or change pane-subtree approval mode; inherit clears the pane override; host-access means no prompts and host execution outside the configured sandbox."
        }
        "approve" => "approve a pending pane-local agent action.",
        "sandbox" => {
            "inspect or change pane-local sandbox state; use --global for persisted enable/disable changes, and manage project trust through the nested trust subcommand."
        }
        "shell-mode" => {
            "set pane or native shell execution mode; use --global to persist the selected mode."
        }
        "compaction-mode" => {
            "inspect or select summary/raw_tail for this pane; reset inherits the default; append --global to persist or reset the default. /compact runs compaction."
        }
        "cd" => {
            "change only the native agent directory: /cd [directory], ~, ~/ or -- for literal operands; no shell evaluation. Requires an idle agent and authorized directory/instruction reads. --sync-pane is unavailable; fresh shell replacement would lose variables, functions, aliases, jobs and unsaved shell state."
        }
        "list-macros" => "list available macros and their #macro prompt names.",
        "list-agents" => {
            "open the human agent browser for the current trusted project; --all shows all current session registrations."
        }
        "name-session" => "assign or replace the current conversation's durable display name.",
        "list-skills" => "list available skills and their $skill prompt names.",
        "sync-builtin-skills" => {
            "synchronize managed built-in skills into the user configuration root."
        }
        "list-modified-files" => "list files modified by this agent conversation.",
        "copy-context" => "copy the current model request context.",
        "copy-trace-log" => "copy the retained pane agent trace log.",
        "copy-patches" => "copy retained apply_patch payloads and statuses.",
        "clear" => "clear the visible conversation and terminal view.",
        "compact" => {
            "compact older context using configured summary or raw_tail mode; keep protected instructions and a complete raw tail."
        }
        "copy" => "copy the latest model say text.",
        "exit" => "hide the agent shell after stopping active work.",
        "init" => "generate a project instruction scaffold.",
        "auth-status" => "show non-secret provider authentication status.",
        "refresh-provider-info" => "refresh cached provider model and quota information.",
        "list-mcp" => "list configured MCP servers and tools.",
        "issue" => {
            "create, inspect, externally edit body/notes, update, or delete project issue records."
        }
        "context-doc" => {
            "create, list, inspect, externally edit, enable, disable, or delete persisted context documents."
        }
        "editor-recovery" => {
            "list, reopen, apply, or discard retained external-editor drafts without displaying their content."
        }
        "show-approvals" => "browse and decide pending approvals for the live session.",
        "show-context" => "browse and delete entries in the current pane conversation.",
        "show-issues" => "browse project issue records and open issue details.",
        "memory" => {
            "inspect or change persistent memory enablement, or externally edit memory content."
        }
        "show-memories" => "browse durable memory records and open memory details.",
        "remember" => "generate durable memories from the current context or a statement.",
        "plan" => "toggle pane-local plan-only mode and remove write sandbox scopes.",
        "model" => "inspect or change model and reasoning settings.",
        "thinking" => "inspect or toggle pane-local model reasoning visibility.",
        "latency" => "inspect or change latency/cost preference.",
        "routing" => "toggle pane-local automatic model sizing.",
        "directive" => "inspect or set a session-scoped developer-instruction addendum.",
        "objective" => {
            "inspect, set, or clear the current conversation's durable published objective."
        }
        "personality" => "inspect or change response personality.",
        "list-personalities" => "browse and select configured response personalities.",
        "loop" => {
            "iterate on a prompt until an iteration completes without apply_patch actions or the loop limit is reached; ordinary failed iterations count toward the limit and may continue. Pass --goal <string> to continue until a completed iteration reports that semantic goal met, --fork to use fresh parent-conversation forks, --new to use fresh empty conversations, or --limit <int> to override the loop limit for this command."
        }
        "resume" => "resume a saved conversation or browse saved conversations.",
        "fork" => "fork the current conversation into a new thread.",
        "new" => "start a fresh conversation in this pane.",
        "status" => "show the current agent shell session status.",
        "reset-status" => "reset pane token-accounting statistics.",
        "stop" => "stop the active agent turn.",
        "log-level" => "inspect or change pane agent log verbosity.",
        "debug-config" => "inspect parsed slash-command config behavior.",
        _ => "run the slash command.",
    }
}

/// Runs the agent shell status display operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn agent_shell_status_display(session: &AgentShellSession) -> String {
    format!(
        "pane: {}\nsession: {}\nvisibility: {}\nrunning turn: {}\ntranscript entries: {}\nlog level: {}\ndirective: {}",
        session.pane_id,
        session.session_id,
        agent_shell_visibility_name(session.visibility),
        session.running_turn_id.as_deref().unwrap_or("none"),
        session.transcript_entries,
        session.log_level.as_str(),
        session
            .directive
            .as_deref()
            .map(|directive| directive.replace('\n', "\\n"))
            .unwrap_or_else(|| "none".to_string())
    )
}

/// Runs the agent shell permissions display operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn agent_shell_permissions_display(summary: AgentShellPermissionSummary) -> String {
    format!(
        "preset={} approval_policy={} bypass={} command_rules={} source=runtime-policy",
        permission_preset_name(summary.preset),
        approval_policy_name(summary.approval_policy),
        summary.approval_bypass,
        summary.command_rule_count
    )
}

/// Runs the permission preset name operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn permission_preset_name(preset: crate::PermissionPreset) -> &'static str {
    preset.as_str()
}

/// Runs the approval policy name operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn approval_policy_name(policy: crate::ApprovalPolicy) -> &'static str {
    policy.as_str()
}

/// Runs the agent shell mcp display operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn agent_shell_mcp_display(summary: &AgentShellMcpSummary) -> String {
    let tools = summary
        .servers
        .iter()
        .map(|server| server.tools.len())
        .sum::<usize>();
    let mut lines = Vec::new();
    lines.push("## MCP Servers".to_string());
    lines.push(String::new());
    lines.push(format!("Servers: {}", summary.servers.len()));
    lines.push(format!("Tools: {tools}"));
    lines.push("Source: runtime-mcp".to_string());
    if summary.servers.is_empty() {
        lines.push(String::new());
        lines.push("No MCP servers are configured.".to_string());
    } else {
        for server in &summary.servers {
            lines.push(String::new());
            agent_shell_mcp_server_lines(server, &mut lines);
        }
    }
    lines.join("\n")
}

/// Appends one MCP server as human-readable `/list-mcp` display lines.
fn agent_shell_mcp_server_lines(server: &AgentShellMcpServerSummary, lines: &mut Vec<String>) {
    lines.push(format!(
        "### `{}` - {}",
        server.server_id,
        agent_shell_mcp_display_text(&server.display_name)
    ));
    lines.push(format!("- State: {}", server.state));
    lines.push(format!("- Status: {}", server.status));
    lines.push(format!("- Enabled: {}", server.enabled));
    lines.push(format!("- Transport: {}", server.transport));
    lines.push(format!("- Blacklisted: {}", server.blacklisted));
    lines.push(format!(
        "- Session blacklisted: {}",
        server.session_blacklisted
    ));
    lines.push(format!("- Retryable: {}", server.retryable));
    if let Some(reason) = server.reason.as_deref() {
        lines.push(format!(
            "- Reason: {}",
            agent_shell_mcp_display_text(reason)
        ));
    }
    agent_shell_mcp_tool_lines(server, lines);
}

/// Appends one MCP server's tools as readable `/list-mcp` display lines.
fn agent_shell_mcp_tool_lines(server: &AgentShellMcpServerSummary, lines: &mut Vec<String>) {
    if server.tools.is_empty() {
        lines.push("- Tools: none".to_string());
        return;
    }
    lines.push(String::new());
    lines.push("| Tool | State | Approval | Permission | Effects | Description |".to_string());
    lines.push("| --- | --- | --- | --- | --- | --- |".to_string());
    for tool in &server.tools {
        lines.push(format!(
            "| `{}` | {} | {} | {} | {} | {} |",
            tool.name,
            tool.state,
            tool.approval,
            tool.permission_required,
            tool.effects,
            agent_shell_mcp_display_text(&tool.description)
        ));
    }
}

/// Normalizes free-form MCP display text for single-line markdown output.
fn agent_shell_mcp_display_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Runs the agent shell visibility name operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn agent_shell_visibility_name(visibility: AgentShellVisibility) -> &'static str {
    match visibility {
        AgentShellVisibility::Hidden => "hidden",
        AgentShellVisibility::Visible => "visible",
        AgentShellVisibility::HidePendingTaskCompletion => "hide-pending-task-completion",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only fresh construction carries birth evidence. Cloned rollback is exact;
    /// delegated/ephemeral/generic bindings and public labels cannot recreate it.
    #[test]
    fn agent_shell_budget_birth_is_native_constructor_bound() {
        let mut store = AgentShellStore::default();
        let original = store.enter_or_resume("%1").unwrap().clone();
        assert!(
            original
                .budget_conversation_birth
                .matches(&original.session_id, &original.native_message_incarnation)
        );
        assert!(
            !original
                .budget_conversation_birth
                .matches("other", &original.native_message_incarnation)
        );
        assert!(
            !original
                .budget_conversation_birth
                .matches(&original.session_id, &Default::default())
        );
        assert!(
            !AgentConversationBirth::default()
                .matches(&original.session_id, &original.native_message_incarnation)
        );
        for kind in [0, 1, 2] {
            let mut bound = store.clone();
            match kind {
                0 => {
                    bound
                        .bind_conversation("%1", &original.session_id, 0)
                        .unwrap();
                }
                1 => {
                    bound
                        .bind_subagent_conversation_with_lineage("%1", "child", 0, None)
                        .unwrap();
                }
                _ => {
                    bound
                        .bind_ephemeral_conversation_with_lineage("%1", "ephemeral", 0, None)
                        .unwrap();
                }
            }
            let session = bound.get("%1").unwrap();
            assert!(
                !session
                    .budget_conversation_birth
                    .matches(&session.session_id, &session.native_message_incarnation)
            );
        }
        let fresh = store.start_new_conversation("%1").unwrap();
        assert!(
            fresh
                .budget_conversation_birth
                .matches(&fresh.session_id, &fresh.native_message_incarnation)
        );
        assert!(
            !original
                .budget_conversation_birth
                .matches(&fresh.session_id, &fresh.native_message_incarnation)
        );
    }

    /// The human current-project browser belongs to discovery, and its help
    /// must distinguish a literal all-session option from model discovery.
    #[test]
    fn agent_shell_help_describes_list_agents_project_and_all() {
        assert_eq!(agent_shell_command_category("list-agents"), "discovery");
        let help = agent_shell_help_display();
        assert!(help.contains("`/list-agents`"), "{help}");
        assert!(help.contains("current trusted project"), "{help}");
        assert!(help.contains("--all"), "{help}");
    }

    /// Verifies command help warns that host access bypasses the configured
    /// sandbox instead of presenting it as an ordinary prompt policy.
    #[test]
    fn agent_shell_help_warns_about_host_access_boundary() {
        let help = agent_shell_help_display();

        assert!(help.contains("host-access means no prompts"), "{help}");
        assert!(
            help.contains("host execution outside the configured sandbox"),
            "{help}"
        );
    }

    /// Verifies MCP catalog inspection appears with the other discovery
    /// commands instead of being presented as a configuration mutation.
    #[test]
    fn agent_shell_help_categorizes_list_mcp_as_discovery() {
        assert_eq!(agent_shell_command_category("list-mcp"), "discovery");

        let help = agent_shell_help_display();
        let discovery = help
            .split("| Discovery |  |  |")
            .nth(1)
            .and_then(|section| section.split("| Work control |  |  |").next())
            .expect("generated help should contain the discovery section");

        assert!(discovery.contains("`/list-mcp`"), "{help}");
    }

    /// Verifies the sandbox hierarchy is the sole configuration entry for
    /// pane sandbox and project-trust management.
    #[test]
    fn agent_shell_help_lists_sandbox_command_only() {
        let help = agent_shell_help_display();

        assert!(help.contains("`/sandbox`"), "{help}");
        assert!(help.contains("pane-local sandbox state"), "{help}");
        assert!(help.contains("nested trust subcommand"), "{help}");
        assert!(!help.contains("`/trust`"), "{help}");
        assert!(!help.contains("`/toolchain`"), "{help}");
    }

    /// Verifies agent shell rejects mismatched turn completion.
    ///
    /// This regression scenario documents the behavior being protected so a
    /// failure points at a concrete contract change rather than an incidental
    /// implementation detail.
    #[test]
    fn agent_shell_rejects_mismatched_turn_completion() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();
        store.start_turn("%1", "turn-1").unwrap();

        let error = store.finish_turn("%1", "turn-2").unwrap_err();

        assert_eq!(error.kind(), crate::AgentShellSessionErrorKind::InvalidArgs);
    }

    /// Assigned append positions include intervening writers and count only the
    /// new suffix on a retry. Foreign or reordered rows fail atomically. This
    /// is a pure session-state contract; archive/admission proof is caller-owned.
    #[test]
    fn agent_shell_assigned_append_observes_gaps_and_rejects_foreign_rows() {
        let mut store = AgentShellStore::default();
        let cid = store
            .enter_or_resume("%assigned")
            .unwrap()
            .session_id
            .clone();
        store.record_transcript_entries("%assigned", 3).unwrap();
        let row = |sequence, conversation_id: &str| crate::transcript::TranscriptEntry {
            conversation_id: conversation_id.into(),
            sequence,
            created_at_unix_seconds: 1,
            role: crate::transcript::TranscriptRole::Assistant,
            turn_id: "assigned-turn".into(),
            agent_id: "agent-%assigned".into(),
            pane_id: "%assigned".into(),
            content: "qualified row".into(),
        };
        store
            .record_transcript_append("%assigned", &[row(5, &cid), row(6, &cid)])
            .unwrap();
        assert_eq!(
            (
                store.get("%assigned").unwrap().transcript_high_water,
                store.get("%assigned").unwrap().transcript_entries
            ),
            (6, 6)
        );
        store
            .retain_recent_transcript_entries("%assigned", 2)
            .unwrap();
        store
            .record_transcript_append("%assigned", &[row(8, &cid)])
            .unwrap();
        let before = store.get("%assigned").unwrap().clone();
        assert_eq!(
            (before.transcript_high_water, before.transcript_entries),
            (8, 4)
        );
        store
            .record_transcript_append("%assigned", &[row(7, &cid), row(8, &cid)])
            .unwrap();
        assert_eq!(store.get("%assigned").unwrap(), &before);
        for invalid in [
            vec![row(9, "foreign")],
            vec![row(10, &cid), row(9, &cid)],
            vec![row(0, &cid)],
        ] {
            assert!(
                store
                    .record_transcript_append("%assigned", &invalid)
                    .is_err()
            );
            assert_eq!(store.get("%assigned").unwrap(), &before);
        }
    }

    /// Compaction changes the raw replay count without moving the logical
    /// frontier. Later accepted rows advance both counters, and an impossible
    /// restored position must fail atomically without modifying either count.
    #[test]
    fn agent_shell_transcript_position_keeps_frontier_across_compaction() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%position").unwrap();
        store.record_transcript_entries("%position", 100).unwrap();
        store
            .retain_recent_transcript_entries("%position", 20)
            .unwrap();
        let session = store.get("%position").unwrap();
        assert_eq!(
            (session.transcript_high_water, session.transcript_entries),
            (100, 20)
        );
        store.record_transcript_entries("%position", 2).unwrap();
        let before = store.get("%position").unwrap().clone();
        assert_eq!(
            (before.transcript_high_water, before.transcript_entries),
            (102, 22)
        );
        assert!(
            store
                .restore_transcript_position(
                    "%position",
                    AgentTranscriptPosition {
                        logical_high_water: 10,
                        active_raw_entries: 11,
                    }
                )
                .is_err()
        );
        assert_eq!(store.get("%position").unwrap(), &before);
        store
            .restore_transcript_position(
                "%position",
                AgentTranscriptPosition {
                    logical_high_water: 102,
                    active_raw_entries: 0,
                },
            )
            .unwrap();
        assert_eq!(store.get("%position").unwrap().transcript_high_water, 102);
    }

    /// Verifies managed restoration changes only conversation metadata while
    /// preserving the exact routed parent turn that owns the shell session.
    #[test]
    fn agent_shell_restores_conversation_for_expected_running_turn() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();
        store.start_turn("%1", "turn-routed-parent").unwrap();
        let original_lineage = store.get("%1").unwrap().prompt_cache_lineage_id.clone();

        let restored = store
            .restore_conversation_for_running_turn_with_lineage(
                "%1",
                "turn-routed-parent",
                "conversation-parent",
                AgentTranscriptPosition::uncompacted(7),
                Some(original_lineage.clone()),
            )
            .unwrap();

        assert_eq!(
            restored.running_turn_id.as_deref(),
            Some("turn-routed-parent")
        );
        assert_eq!(restored.session_id, "conversation-parent");
        assert_eq!(restored.transcript_entries, 7);
        assert_eq!(restored.prompt_cache_lineage_id, original_lineage);
        assert!(!restored.ephemeral);
        assert!(
            restored
                .ephemeral_transcript_source_conversation_id
                .is_none()
        );
    }

    /// Verifies managed restoration cannot replace a conversation owned by a
    /// different live turn, preserving the ordinary anti-orphaning guard.
    #[test]
    fn agent_shell_rejects_running_conversation_restore_for_wrong_turn() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();
        store.start_turn("%1", "turn-current").unwrap();
        let original_conversation = store.get("%1").unwrap().session_id.clone();

        let error = store
            .restore_conversation_for_running_turn_with_lineage(
                "%1",
                "turn-stale",
                "conversation-parent",
                AgentTranscriptPosition::uncompacted(3),
                None,
            )
            .unwrap_err();

        assert_eq!(error.kind(), crate::AgentShellSessionErrorKind::Conflict);
        assert_eq!(store.get("%1").unwrap().session_id, original_conversation);
        assert_eq!(
            store.get("%1").unwrap().running_turn_id.as_deref(),
            Some("turn-current")
        );
    }

    /// Verifies durable child binding preserves persistence while recording a
    /// subagent origin distinct from ordinary root conversations.
    #[test]
    fn agent_shell_binds_durable_subagent_conversation_kind() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();

        let child = store
            .bind_subagent_conversation_with_lineage(
                "%1",
                "conversation-child",
                3,
                Some("lineage-child".to_string()),
            )
            .unwrap();

        assert_eq!(child.session_id, "conversation-child");
        assert_eq!(child.conversation_kind, AgentConversationKind::Subagent);
        assert_eq!(child.transcript_entries, 3);
        assert_eq!(child.prompt_cache_lineage_id, "lineage-child");
        assert!(!child.ephemeral);
        assert!(child.ephemeral_transcript_source_conversation_id.is_none());
    }

    /// Verifies that hiding an agent shell immediately returns pane input focus
    /// to the user even when a turn continues in the background. Finishing the
    /// turn keeps the same session while transcript state remains tied to
    /// durable transcript writes.
    #[test]
    fn agent_shell_resumes_per_pane_and_hides_immediately_during_running_turn() {
        let mut store = AgentShellStore::default();
        let first_session_id = store.enter_or_resume("%1").unwrap().session_id.to_string();
        assert!(looks_like_uuid_v4(&first_session_id));

        store.start_turn("%1", "turn-1").unwrap();
        let pending = store.request_exit("%1").unwrap();
        assert_eq!(pending.visibility, AgentShellVisibility::Hidden);

        let hidden = store.finish_turn("%1", "turn-1").unwrap();
        assert_eq!(hidden.visibility, AgentShellVisibility::Hidden);
        assert_eq!(hidden.transcript_entries, 0);
        let recorded = store.record_transcript_entries("%1", 3).unwrap();
        assert_eq!(recorded.transcript_entries, 3);

        let resumed = store.enter_or_resume("%1").unwrap();
        assert_eq!(resumed.session_id, first_session_id);
        assert_eq!(resumed.visibility, AgentShellVisibility::Visible);
        assert_eq!(resumed.transcript_entries, 3);

        let other = store.enter_or_resume("%2").unwrap();
        assert!(looks_like_uuid_v4(&other.session_id));
        assert_ne!(other.session_id, first_session_id);
    }

    /// Verifies a session captures the complete action schema exactly once so
    /// configuration reloads cannot alter an existing provider conversation.
    #[test]
    fn agent_shell_retains_first_captured_action_schema() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();
        let initial = AllowedActionSet::from_actions([
            crate::AllowedAction::Say,
            crate::AllowedAction::SpawnAgent,
        ])
        .with_spawn_agent_sizing(crate::SpawnAgentSizing {
            sizes: vec![crate::SpawnAgentSizeOption {
                size: "small".to_string(),
                profile_name: "test-small".to_string(),
                execution_profile: None,
                allowed_reasoning_efforts: vec!["low".to_string()],
            }],
        });

        store
            .capture_allowed_actions("%1", initial.clone())
            .unwrap();
        store
            .capture_allowed_actions(
                "%1",
                AllowedActionSet::from_actions([crate::AllowedAction::Say]),
            )
            .unwrap();

        assert_eq!(
            store.get("%1").unwrap().allowed_actions.as_ref(),
            Some(&initial)
        );
    }

    /// Captured project membership is preserved across subsequent capture
    /// attempts, preventing a later pane directory observation from moving a
    /// live conversation into a different MMP audience.
    #[test]
    fn agent_shell_preserves_first_captured_project_scope() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();
        let first = crate::messaging::ProjectMembership::from_canonical_root(
            std::path::PathBuf::from("/repo/one"),
        );
        let second = crate::messaging::ProjectMembership::from_canonical_root(
            std::path::PathBuf::from("/repo/two"),
        );

        store.capture_project_scope("%1", first.clone()).unwrap();
        store.capture_project_scope("%1", second).unwrap();

        assert_eq!(
            store.get("%1").unwrap().project_scope.as_ref(),
            Some(&first)
        );
    }

    /// A durable root replacement deliberately drops the prior conversation's
    /// membership, while an ephemeral bind retains the owning conversation's
    /// stable audience for later restoration.
    #[test]
    fn durable_root_replacement_clears_project_scope_but_ephemeral_binding_preserves_it() {
        let mut store = AgentShellStore::default();
        store.enter_or_resume("%1").unwrap();
        let scope = crate::messaging::ProjectMembership::from_canonical_root(
            std::path::PathBuf::from("/repo/one"),
        );
        store.capture_project_scope("%1", scope.clone()).unwrap();

        store
            .bind_ephemeral_conversation_with_lineage("%1", "ephemeral", 0, None)
            .unwrap();
        assert_eq!(
            store.get("%1").unwrap().project_scope.as_ref(),
            Some(&scope)
        );

        store.bind_conversation("%1", "replacement", 0).unwrap();
        assert!(store.get("%1").unwrap().project_scope.is_none());
    }

    /// Reports whether one string is a lowercase RFC 4122 UUIDv4.
    fn looks_like_uuid_v4(value: &str) -> bool {
        let bytes = value.as_bytes();
        bytes.len() == 36
            && bytes[8] == b'-'
            && bytes[13] == b'-'
            && bytes[18] == b'-'
            && bytes[23] == b'-'
            && bytes[14] == b'4'
            && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
            && bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit())
    }
}
