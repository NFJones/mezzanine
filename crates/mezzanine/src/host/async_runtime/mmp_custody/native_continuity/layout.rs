//! Hosted layout publication before opening a new registration interval.
//! The assignment is a layout pointer, never authority to import native epochs.

use super::*;
use crate::storage::local_assignment::{
    LocalAssignmentCheckpoint, LocalSessionAssignmentRepository, LocalSessionAssignmentState,
};
use crate::storage::snapshot::SnapshotRepository;
use mez_agent::messaging::{
    MessageNativeContinuitySnapshot, MessageServiceSnapshot, MessageStorageSnapshotRequest,
};

/// Installed only by the supervisor of an actual private hosted assignment.
#[derive(Clone)]
pub(in crate::host::async_runtime) struct HostedLayout {
    pub(in crate::host::async_runtime) assignments: LocalSessionAssignmentRepository,
    pub(in crate::host::async_runtime) snapshots: SnapshotRepository,
    pub(in crate::host::async_runtime) boot: u64,
}

/// One actor point. A failed publication cannot be reused for a different
/// registration; the next pre-issuance attempt takes a fresh bounded capture.
pub(in crate::host::async_runtime) struct Capture {
    host: HostedLayout,
    /// The same private store used by the session's metadata writer.
    transcripts: crate::storage::transcript::AgentTranscriptStore,
    request: MessageStorageSnapshotRequest,
    session: mez_mux::session::Session,
    build: Box<
        dyn FnOnce(MessageServiceSnapshot) -> crate::runtime::RuntimeSnapshotOwnedCreationContext
            + Send,
    >,
}

impl HostedLayout {
    pub(in crate::host::async_runtime) fn capture(
        &self,
        service: &crate::runtime::RuntimeSessionService,
        scope: &MessageStorageScope,
    ) -> Result<Capture> {
        let request = service
            .message_service()
            .prepare_registration_snapshot(scope)
            .map_err(lower_error)?;
        let (session, build) = service.host_checkpoint_capture();
        Ok(Capture {
            host: self.clone(),
            transcripts: service
                .agent_transcript_store()
                .cloned()
                .ok_or_else(ownership_error)?,
            request,
            session,
            build: Box::new(build),
        })
    }
}

impl Capture {
    /// Runs only on the registration worker. A concurrent scheduled snapshot
    /// competes through the same generation CAS; never overwrite its successor
    /// with an older capture or delete the prior layout on uncertain commit.
    pub(super) fn publish(
        self,
        store: &mut crate::storage::mmp_custody::ownership::OwnedCustodyStore<'_>,
        fact: &MessageNativeContinuitySnapshot,
    ) -> Result<mez_transcript_store::NativeRegistrationGuard> {
        let id = self.session.id.as_str();
        let host = self.host;
        let active = host
            .assignments
            .get(id)?
            .filter(|a| {
                a.boot_generation == host.boot && a.state == LocalSessionAssignmentState::Active
            })
            .ok_or_else(ownership_error)?;
        let prior = active
            .checkpoint
            .filter(|c| c.snapshot_id.starts_with("host-mmp-"))
            .ok_or_else(ownership_error)?;
        // The ordinary metadata writer is independent of the actor. Queuing
        // its effect is not evidence that restart can recover this interval.
        let (origin, records) = self.transcripts.capture_native_session_metadata(id)?;
        let pane = fact
            .identity
            .pane_id
            .as_deref()
            .ok_or_else(ownership_error)?;
        let conversation = fact.native.owner.conversation_id();
        let mut candidates = records
            .iter()
            .filter(|r| r.pane_id == pane || r.conversation_id == conversation);
        let row = candidates.next().ok_or_else(ownership_error)?;
        if candidates.next().is_some()
            || row.pane_id != pane
            || row.conversation_id != conversation
            || row.native_message_incarnation != Some(fact.native.shell_incarnation)
        {
            return Err(ownership_error());
        }
        let project =
            crate::runtime::RuntimeSessionService::runtime_project_scope_from_persisted_root(
                row.project_root.as_deref(),
            )?;
        if !fact.matches_project_scope(&project.map(|p| p.scope_id())) {
            return Err(ownership_error());
        }
        drop(records);
        let verified = self.request.write().verify(store).map_err(lower_error)?;
        let (state, _lease) = self.request.finish(verified).map_err(lower_error)?;
        if !state
            .storage_snapshot
            .as_ref()
            .is_some_and(|s| s.native.contains(&fact.native))
            || !self.session.windows().iter().any(|window| {
                Some(window.id.as_str()) == fact.identity.window_id.as_deref()
                    && window
                        .panes()
                        .iter()
                        .any(|pane| Some(pane.id.as_str()) == fact.identity.pane_id.as_deref())
            })
        {
            return Err(ownership_error());
        }
        let context = (self.build)(state);
        let candidate = format!(
            "host-mmp-{}-{}-{}-{:032x}",
            id.trim_start_matches('$'),
            host.boot,
            active.assignment_generation,
            rand::random::<u128>()
        );
        let snapshot = host.snapshots.publish(
            &candidate,
            Some(format!("local checkpoint {id}")),
            id,
            || {
                crate::storage::snapshot::capture_payload(
                    &self.session,
                    context.as_creation_context(),
                )
            },
        )?;
        let guard = (|| -> Result<_> {
            store.revalidate()?;
            Ok(origin.lock_for_registration()?)
        })()
        .inspect_err(|_| {
            // No assignment write has been attempted for this unique candidate.
            let _ = host.snapshots.delete(&candidate);
        })?;
        let now = active.updated_at_unix_seconds;
        let updated = host.assignments.update_checkpoint(
            id,
            host.boot,
            active.assignment_generation,
            LocalAssignmentCheckpoint {
                session_id: id.to_owned(),
                snapshot_id: candidate.clone(),
                snapshot_version: snapshot.version,
                recorded_at_unix_seconds: now,
            },
            now,
        );
        if let Err(error) = updated {
            if host.assignments.get(id).is_ok_and(|current| {
                current
                    .and_then(|a| a.checkpoint)
                    .is_none_or(|c| c.snapshot_id != candidate)
            }) {
                let _ = host.snapshots.delete(&candidate);
            }
            return Err(error);
        }
        let _ = host.snapshots.delete(&prior.snapshot_id);
        Ok(guard)
    }
}
