//! Product integration for session snapshots. The store owns the files and
//! validated restore data; the product selects roots, captures runtime state,
//! and constructs live sessions using the resolved shell.

mod restore;

/// Projects a live session using the selected caller's landing focus and
/// sanitized shell metadata. The store neither selects nor starts a shell.
pub(crate) fn capture_payload(
    session: &mez_mux::session::Session,
    context: SnapshotCreationContext<'_>,
) -> SessionSnapshotPayload {
    SessionSnapshotPayload::from_captured_topology(
        mez_snapshot_store::SnapshotTopology {
            session_id: &session.id,
            name: &session.name,
            state: session.state,
            size: session.authoritative_size,
            windows: session.windows(),
            window_groups: session.window_groups(),
            landing: session
                .snapshot_landing_navigation(context.navigation_source_client_id)
                .unwrap_or_default(),
            shell: mez_snapshot_store::SnapshotShellMetadata {
                path: session.shell.path().display().to_string(),
                source: session.shell.source_name().to_string(),
                used_fallback: session.shell.used_fallback(),
            },
        },
        context,
    )
}

pub(crate) use restore::SnapshotRestoreExt;
pub use restore::SnapshotRestoreResult;
pub(crate) use restore::session_restore_input;

pub use mez_snapshot_store::{
    LayoutLoadPlan, SessionSnapshotPayload, SnapshotAgentSession, SnapshotApprovalGrantMetadata,
    SnapshotApprovalRequestMetadata, SnapshotConfigDiagnostic, SnapshotConfigLayerMetadata,
    SnapshotCreationContext, SnapshotFrameSettings, SnapshotFrameState, SnapshotKind,
    SnapshotMcpExternalCapability, SnapshotMcpServerState, SnapshotMcpToolEffects,
    SnapshotMcpToolState, SnapshotPaneCapture, SnapshotRepository, SnapshotState,
    SnapshotUnsettledPeerPresentation,
};
pub(crate) use mez_snapshot_store::{
    MAX_UNSETTLED_PEER_PRESENTATION_BYTES, MAX_UNSETTLED_PEER_PRESENTATION_PAYLOAD_BYTES,
    MAX_UNSETTLED_PEER_PRESENTATIONS, peer_presentation_source_bytes,
};
#[cfg(test)]
pub use mez_snapshot_store::{
    PaneSnapshotPayload, SnapshotLandingNavigation, SnapshotManifest, SnapshotPaneGeometry,
    SnapshotSessionState, SnapshotShellMetadata, WindowGroupSnapshotPayload, WindowSnapshotPayload,
};
