//! Adopts checked snapshot data with a product-resolved session shell.

use crate::error::{MezError, MezErrorKind, Result};
use crate::host::shell::ResolvedShell;
use mez_mux::session::{Session, SessionRestoreInput};
use mez_snapshot_store::{SnapshotManifest, checked_restore_input};

use super::{LayoutLoadPlan, SessionSnapshotPayload, SnapshotRepository};

/// A reconstructed session and the limitations of its stored state.
#[derive(Debug, Clone)]
pub struct SnapshotRestoreResult {
    pub session: Session,
    pub resume_plan: LayoutLoadPlan,
}

/// Validates payloads for runtime paths that already own the restore context.
pub(crate) fn session_restore_input(
    payload: &SessionSnapshotPayload,
) -> Result<SessionRestoreInput> {
    Ok(mez_snapshot_store::session_restore_input(payload)?)
}

fn restore_loaded_session(
    manifest: &SnapshotManifest,
    payload: &SessionSnapshotPayload,
    shell: ResolvedShell,
) -> Result<SnapshotRestoreResult> {
    let (input, resume_plan) = checked_restore_input(manifest, payload)?;
    let session = Session::from_restore_input(shell, input)?;
    Ok(SnapshotRestoreResult {
        session,
        resume_plan,
    })
}

/// Product-only restore operations over the snapshot store.
pub(crate) trait SnapshotRestoreExt {
    fn restore_session(
        &self,
        snapshot_id: &str,
        shell: ResolvedShell,
    ) -> Result<SnapshotRestoreResult>;
    fn restore_session_from_payload_async(
        &self,
        snapshot_id: &str,
        payload: &SessionSnapshotPayload,
        shell: ResolvedShell,
    ) -> impl Future<Output = Result<SnapshotRestoreResult>> + Send;
    fn restore_latest_session(
        &self,
        session_id: Option<&str>,
        shell: ResolvedShell,
    ) -> Result<SnapshotRestoreResult>;
}

impl SnapshotRestoreExt for SnapshotRepository {
    fn restore_session(
        &self,
        snapshot_id: &str,
        shell: ResolvedShell,
    ) -> Result<SnapshotRestoreResult> {
        let manifest = self.inspect(snapshot_id)?;
        let payload = self.inspect_payload(snapshot_id)?;
        restore_loaded_session(&manifest, &payload, shell)
    }

    async fn restore_session_from_payload_async(
        &self,
        snapshot_id: &str,
        payload: &SessionSnapshotPayload,
        shell: ResolvedShell,
    ) -> Result<SnapshotRestoreResult> {
        let manifest = self.inspect_async(snapshot_id).await?;
        restore_loaded_session(&manifest, payload, shell)
    }

    fn restore_latest_session(
        &self,
        session_id: Option<&str>,
        shell: ResolvedShell,
    ) -> Result<SnapshotRestoreResult> {
        let latest = self
            .latest(session_id)?
            .ok_or_else(|| MezError::new(MezErrorKind::NotFound, "no matching snapshot found"))?;
        self.restore_session(&latest.id, shell)
    }
}
