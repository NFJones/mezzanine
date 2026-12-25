//! Checked replay counters captured under the transcript's mutation lease.
//!
//! Archive/display counts, logical sequence frontiers, and raw-tail row counts
//! are separate domains. Validation proves the archive is contiguous before its
//! row count may stand for a sequence frontier. Selective summaries do not
//! remove physical tail rows; canonical replay applies their coverage later.
//! Replay readers also capture the epoch and checked row projection under one
//! lease, so policy cannot combine an old summary with a separately read tail.
//! Legacy summary accounting may be imported atomically under that same lease;
//! this never changes replay coverage or raw source. Returned snapshots own
//! their payload but do not retain the mutation lane beyond the coherent read.
//!
//! A frozen one-head source carries its own checked identity and membership;
//! pane row counts cannot select a different projection. Original-source escrow
//! qualifies exact delayed source copies under this lease and captures original
//! new authored rows for the runtime's accounting/native-source gate. Unaccounted
//! or unsupported semantic source still refuses. Version-six archive cuts omit
//! qualified physical prefixes independently of model membership, checking old
//! pending rows against full-field images plus their captured original IDs.
//! Pinned ephemeral captures and ordinary receipt recovery remain separate work.

use super::store::{ConversationTranscriptRead, ConversationTranscriptView};
use super::{AgentCompactionEpoch, AgentPresentationEntry, AgentTranscriptStore};
use crate::{Result, TranscriptStoreError};
use mez_agent::AgentTranscriptPosition;

/// One leased resume source with independently qualified replay counters.
pub struct ResumeReplaySnapshot {
    /// Existing mutation lease held until the caller adopts or drops the source.
    pub lease: std::fs::File,
    /// Complete durable terminal presentation captured under the same lease.
    pub presentation_entries: Vec<AgentPresentationEntry>,
    /// Checked logical frontier and retained raw-tail count, not model blocks.
    pub position: AgentTranscriptPosition,
}

/// Authoritative epoch and checked rows decoded in one mutation lane.
/// Only the committed rows can justify durable publication; logical rows also
/// contain checked, deduplicated actor-captured pending appends.
pub struct ConversationReplaySnapshot {
    /// Validated durable prefix/selective projection from this exact read.
    pub epoch: Option<AgentCompactionEpoch>,
    /// Checked one-head source shared with consumers of this exact read;
    /// mutually exclusive with a legacy projection.
    pub replay: Option<std::sync::Arc<super::replay_epoch::ReplayEpochSnapshot>>,
    /// Checked archive and logical rows selected using the captured epoch.
    pub view: ConversationTranscriptView,
    /// Legacy origins captured with the same physical/logical row window.
    pub row_origins: super::TranscriptRowOrigins,
    /// Descriptive costs loaded for the exact original selected occurrences.
    pub row_records: super::TranscriptRowRecords,
    /// Latest original stable carrier within the same checked visible source.
    pub stable_records: Option<super::TranscriptStableSnapshot>,
    /// Receipt-owned baseline before row one, retained for bounded fork copies.
    pub initial_stable_records: Option<super::TranscriptStableSnapshot>,
    /// Exact old pending rows omitted only after cut/index validation. Runtime
    /// still requires the captured original append proposal's same occurrences.
    pub settled_pending_origins: super::TranscriptRowOrigins,
}

/// Pinned bounds, legacy bounds and explicit fork wire capture are distinct.
struct SourceProjectionFrontiers {
    frozen: Option<u64>,
    legacy: Option<u64>,
    fork: Option<u64>,
}

impl ConversationReplaySnapshot {
    /// Selects the baseline preceding the physical tail from already checked
    /// rows. Reuses the latest capture when possible; otherwise probes only the
    /// omitted in-memory prefix, never rereading the archive or recounting costs.
    /// A later retained carrier must not become an earlier child's baseline.
    pub fn stable_records_through(
        &self,
        through: u64,
    ) -> Result<Option<Vec<mez_agent::StableContextBlockRecord>>> {
        let selected = if self
            .stable_records
            .as_ref()
            .is_some_and(|snapshot| snapshot.sequence() <= through)
        {
            self.stable_records.clone()
        } else {
            let mut capture = crate::StableRecordCapture::new(Some(through));
            for row in self
                .view
                .logical
                .iter()
                .take_while(|row| row.sequence <= through)
            {
                capture.observe(row);
            }
            capture
                .finish()
                .or_else(|| self.initial_stable_records.clone())
        };
        selected
            .map(|snapshot| snapshot.records().map(Vec::from))
            .transpose()
    }
}

impl AgentTranscriptStore {
    /// Reads one epoch and its policy-selected checked row window under the same
    /// mutation lease. The pure selector receives only that epoch and may skip
    /// row decoding when the captured owner has no replay work. Malformed epoch,
    /// missing required history, conflicting pending rows, and gaps remain errors.
    #[cfg(any(test, feature = "test-support"))]
    pub fn conversation_replay_snapshot(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
    ) -> Result<ConversationReplaySnapshot> {
        let (snapshot, ()) =
            self.conversation_replay_projection(conversation_id, pending, select, |_| {
                Ok::<_, crate::TranscriptStoreError>(((), Vec::new()))
            })?;
        Ok(snapshot)
    }

    /// Projects checked source once under its original mutation lease and
    /// persists only successful rendered committed-row accounting. The callback
    /// must be pure: it may not reenter storage or acquire another owner lease.
    /// Returned data owns its payload, never the mutation lane. Errors withhold
    /// cache publication; costs grant no semantic or execution authority.
    pub fn conversation_replay_projection<T, E>(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
        project: impl FnOnce(
            &ConversationReplaySnapshot,
        )
            -> std::result::Result<(T, Vec<(u64, mez_agent::ContextBlockRecord)>), E>,
    ) -> std::result::Result<(ConversationReplaySnapshot, T), E>
    where
        E: From<TranscriptStoreError>,
    {
        self.conversation_replay_projection_with_frontier(
            conversation_id,
            pending,
            None,
            select,
            project,
        )
    }

    /// Captures source and stable provenance from the same archive validation
    /// pass, capped to an original ephemeral/history frontier before origin or
    /// accounting adoption. Later physical rows cannot enter the frozen source.
    pub fn conversation_replay_projection_with_frontier<T, E>(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        frontier: Option<u64>,
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
        project: impl FnOnce(
            &ConversationReplaySnapshot,
        )
            -> std::result::Result<(T, Vec<(u64, mez_agent::ContextBlockRecord)>), E>,
    ) -> std::result::Result<(ConversationReplaySnapshot, T), E>
    where
        E: From<TranscriptStoreError>,
    {
        self.conversation_replay_projection_with_owner(
            conversation_id,
            pending,
            frontier,
            select,
            |snapshot, _| project(snapshot),
        )
    }

    /// Also moves the fresh typed restore from this read into the pure projection.
    /// It carries no prior live owner, and is never retained by the snapshot.
    pub fn conversation_replay_projection_with_owner<T, E>(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        frontier: Option<u64>,
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
        project: impl FnOnce(
            &ConversationReplaySnapshot,
            Option<mez_agent::ReplayEpochContext>,
        )
            -> std::result::Result<(T, Vec<(u64, mez_agent::ContextBlockRecord)>), E>,
    ) -> std::result::Result<(ConversationReplaySnapshot, T), E>
    where
        E: From<TranscriptStoreError>,
    {
        self.conversation_source_projection(
            conversation_id,
            pending,
            SourceProjectionFrontiers {
                frozen: frontier,
                legacy: None,
                fork: None,
            },
            select,
            |snapshot, _, owner| project(snapshot, owner),
        )
    }

    /// Captures a loop's current typed head, or its admitted legacy raw window.
    /// A pre-existing count-only NoStore binding still cannot select a typed
    /// head; only a new durable-parent read may select that head explicitly.
    pub fn conversation_loop_source_projection<T, E>(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        frozen_frontier: Option<u64>,
        legacy_frontier: u64,
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
        project: impl FnOnce(
            &ConversationReplaySnapshot,
        )
            -> std::result::Result<(T, Vec<(u64, mez_agent::ContextBlockRecord)>), E>,
    ) -> std::result::Result<(ConversationReplaySnapshot, T), E>
    where
        E: From<TranscriptStoreError>,
    {
        self.conversation_source_projection(
            conversation_id,
            pending,
            SourceProjectionFrontiers {
                frozen: frozen_frontier,
                legacy: Some(legacy_frontier),
                fork: None,
            },
            select,
            |snapshot, _, _| project(snapshot),
        )
    }

    /// Fork capture also retains original raw wire images under this same
    /// lease. This explicit copy operation may inspect the frozen archive;
    /// ordinary history reads continue to use their bounded manifest cursor.
    pub fn conversation_fork_source_projection<T, E>(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        frozen_frontier: Option<u64>,
        legacy_frontier: u64,
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
        project: impl FnOnce(
            &ConversationReplaySnapshot,
            &[mez_agent::TranscriptEntry],
        )
            -> std::result::Result<(T, Vec<(u64, mez_agent::ContextBlockRecord)>), E>,
    ) -> std::result::Result<(ConversationReplaySnapshot, T), E>
    where
        E: From<TranscriptStoreError>,
    {
        self.conversation_source_projection(
            conversation_id,
            pending,
            SourceProjectionFrontiers {
                frozen: frozen_frontier,
                legacy: Some(legacy_frontier),
                fork: Some(legacy_frontier),
            },
            select,
            |snapshot, rows, _| project(snapshot, rows),
        )
    }

    fn conversation_source_projection<T, E>(
        &self,
        conversation_id: &str,
        pending: &[mez_agent::TranscriptEntry],
        frontiers: SourceProjectionFrontiers,
        select: impl FnOnce(Option<&AgentCompactionEpoch>) -> Option<(ConversationTranscriptRead, bool)>,
        project: impl FnOnce(
            &ConversationReplaySnapshot,
            &[mez_agent::TranscriptEntry],
            Option<mez_agent::ReplayEpochContext>,
        )
            -> std::result::Result<(T, Vec<(u64, mez_agent::ContextBlockRecord)>), E>,
    ) -> std::result::Result<(ConversationReplaySnapshot, T), E>
    where
        E: From<TranscriptStoreError>,
    {
        self.require_no_startup_refusal(conversation_id)?;
        let lease = self.acquire_conversation_lock(conversation_id)?;
        self.require_no_startup_refusal(conversation_id)?;
        self.check_replay_compatibility_locked(conversation_id)?;
        // Only an authenticated interrupted writer may precede the normal
        // handoff probe. Strict readers cannot consume its unfinished frame.
        let interrupted = self.sealed_suffix_owner(conversation_id)?.is_some();
        if interrupted
            && !self.recover_revalidated_interrupted_prefix_locked(conversation_id, &lease)?
        {
            self.recover_accounted_appends_for_replay_locked(conversation_id, &lease)?;
        }
        let mut checked_legacy = self.checked_legacy_handoff_rows_locked(conversation_id)?;
        if !interrupted
            && self.recover_accounted_appends_for_replay_locked(conversation_id, &lease)?
        {
            checked_legacy = None;
        }
        let (mut replay, owner) = self
            .replay_epoch_snapshot_with_owner_locked(conversation_id)?
            .unzip();
        let frontier = frontiers
            .frozen
            .or_else(|| replay.is_none().then_some(frontiers.legacy).flatten());
        let epoch = if replay.is_some() {
            None
        } else {
            self.compaction_epoch_locked(conversation_id)?
        };
        let mut stable = crate::StableRecordCapture::new(frontier);
        let read = if replay.is_some() {
            if frontier.is_some() {
                return Err(E::from(TranscriptStoreError::conflict(
                    "frozen source requires its original replay checkpoint",
                )));
            }
            Some((ConversationTranscriptRead::All, true))
        } else {
            select(epoch.as_ref())
        };
        let cursor_view = replay
            .as_ref()
            .map(|snapshot| self.replay_cursor_view_locked(conversation_id, snapshot, pending))
            .transpose()?
            .flatten();
        // Only a successful typed cursor can substitute for a lifetime scan.
        if cursor_view.is_none() {
            self.check_revalidated_startup_prefix_locked(conversation_id)?;
        }
        let mut settled_pending_origins = super::TranscriptRowOrigins::new();
        let mut view = if let Some((view, origins)) = cursor_view {
            settled_pending_origins = origins;
            view
        } else if let (None, Some((ConversationTranscriptRead::Latest(count), _)), Some(rows)) =
            (&replay, read, checked_legacy)
        {
            self.latest_from_checked_legacy_rows_locked(
                conversation_id,
                count,
                pending,
                rows,
                &mut stable,
            )?
        } else {
            match read {
                Some((read, required)) => self
                    .conversation_transcript_view_with_stable_records_locked(
                        conversation_id,
                        read,
                        required,
                        pending,
                        &lease,
                        if replay.is_none() {
                            Some(&mut stable)
                        } else {
                            None
                        },
                    )?,
                None => ConversationTranscriptView {
                    committed: Vec::new(),
                    logical: Vec::new(),
                },
            }
        };
        if let Some(frontier) = frontier {
            view.committed.retain(|row| row.sequence <= frontier);
            view.logical.retain(|row| row.sequence <= frontier);
        }
        if let Some(replay) = &mut replay {
            self.qualify_replay_source_copies_locked(conversation_id, replay, &view)?;
            // A delayed copy is not a later stable producer. Only genuinely new
            // rows can supersede the checkpoint's descriptive baseline.
            for row in &view.logical {
                if !replay.row_is_qualified_copy(row.sequence) {
                    stable.observe(row);
                }
            }
        }
        let initial_stable_records = if read.is_some() {
            self.initial_row_accounting_locked(conversation_id)?
                .and_then(|accounting| {
                    accounting
                        .stable_records()
                        .map(super::TranscriptStableSnapshot::from_initial)
                })
        } else {
            None
        };
        let stable_records = stable.finish().or_else(|| {
            replay
                .is_none()
                .then(|| initial_stable_records.clone())
                .flatten()
        });
        let row_origins = self.transcript_row_origins_locked(conversation_id, &view.logical)?;
        if let Some(snapshot) = &stable_records
            && let Some(origin) = snapshot.occurrence
        {
            self.validate_stable_carrier_origin_locked(
                conversation_id,
                snapshot.sequence(),
                origin,
            )?;
        }
        let row_records = self.transcript_row_records_locked(conversation_id, &row_origins)?;
        let snapshot = ConversationReplaySnapshot {
            epoch,
            replay: replay.map(std::sync::Arc::new),
            view,
            row_origins,
            row_records,
            stable_records,
            initial_stable_records,
            settled_pending_origins,
        };
        let fork_rows = if let Some(frontier) = frontiers.fork.filter(|_| snapshot.replay.is_some())
        {
            self.conversation_transcript_view_locked(
                conversation_id,
                ConversationTranscriptRead::Through(frontier),
                true,
                pending,
                &lease,
            )?
            .logical
        } else {
            Vec::new()
        };
        let (value, records) = project(&snapshot, &fork_rows, owner)?;
        self.save_rendered_row_records_locked(conversation_id, &snapshot, &records)?;
        Ok((snapshot, value))
    }

    /// Captures presentation and replay position without racing a transcript
    /// append or epoch publication. Missing required history, malformed rows,
    /// and a boundary beyond the archive fail rather than shorten replay.
    pub fn lock_resume_replay_snapshot(
        &self,
        conversation_id: &str,
        required_archive: bool,
    ) -> Result<ResumeReplaySnapshot> {
        self.lock_resume_replay_snapshot_impl(conversation_id, required_archive, false)
    }

    /// Captures an explicit resume source only when its committed chronology
    /// covers current checkpoint and receipt evidence without settling either.
    pub fn lock_direct_resume_replay_snapshot(
        &self,
        conversation_id: &str,
    ) -> Result<ResumeReplaySnapshot> {
        self.lock_resume_replay_snapshot_impl(conversation_id, false, true)
    }

    /// Shares the source lease and replay checks without imposing explicit
    /// adoption's cross-session inventory check on automatic restore.
    fn lock_resume_replay_snapshot_impl(
        &self,
        conversation_id: &str,
        required_archive: bool,
        direct: bool,
    ) -> Result<ResumeReplaySnapshot> {
        self.require_no_startup_refusal(conversation_id)?;
        let (lease, presentation_entries, _) = self.lock_presentation_snapshot(conversation_id)?;
        self.require_no_startup_refusal(conversation_id)?;
        self.check_revalidated_startup_prefix_locked(conversation_id)?;
        let revalidated_frontier = self.revalidated_startup_frontier(conversation_id)?;
        self.check_replay_compatibility_locked(conversation_id)?;
        let logical_high_water = match self.validate_restored_transcript(conversation_id) {
            Ok(count) => count,
            Err(error)
                if !required_archive
                    && (error.kind() == crate::error::TranscriptStoreErrorKind::NotFound
                        || error.io_kind() == Some(std::io::ErrorKind::NotFound)) =>
            {
                0
            }
            Err(error) => return Err(error),
        };
        self.check_revalidation_origins_locked(conversation_id, logical_high_water, false, |_| {
            true
        })?;
        if direct {
            self.check_recovery_summary_frontier_locked(conversation_id, logical_high_water)?;
            if self.has_checkpoint_beyond_resume_locked(conversation_id, logical_high_water)? {
                return Err(TranscriptStoreError::conflict(
                    "saved conversation is shorter than a current session checkpoint; recover it in the owning session before resuming",
                ));
            }
            self.check_direct_resume_receipts_locked(conversation_id, logical_high_water)?;
        }
        if let Some(required) = revalidated_frontier
            && logical_high_water < required
        {
            return Err(TranscriptStoreError::conflict(
                "revalidated archive no longer meets its saved checkpoint frontier; repair the source or use /new",
            ));
        }
        // A typed authority owns retained membership independently of physical
        // row counts. Reuse its checked cut for counters; never decode that
        // manifest as a legacy prefix or infer its head from the pane count.
        self.validate_terminal_compaction_handoffs_locked(conversation_id)?;
        let prefix = match self.replay_epoch_snapshot_locked(conversation_id)? {
            Some(replay) => {
                if revalidated_frontier.is_some() {
                    self.check_revalidated_replay_tail_locked(conversation_id, &replay)?;
                }
                replay.covered_archive_frontier()
            }
            None => self
                .compaction_epoch_locked(conversation_id)?
                .map_or(0, |epoch| epoch.through_sequence),
        };
        let active_raw_entries = logical_high_water.checked_sub(prefix).ok_or_else(|| {
            TranscriptStoreError::invalid_state(
                "compaction prefix exceeds checked transcript frontier",
            )
        })?;
        Ok(ResumeReplaySnapshot {
            lease,
            presentation_entries,
            position: AgentTranscriptPosition {
                logical_high_water,
                active_raw_entries,
            },
        })
    }
}
