//! A real registration assignment, original source and canonical commit survive
//! abrupt child exit. Only the router's normal recovery inputs cross processes.

use super::*;
use crate::host::async_runtime::{AsyncRuntimeActorConfig, AsyncRuntimeSessionActor};
use crate::host::router::tests::{offline_custody_router, test_config};
use crate::host::session::custody_root_for_tests;
use crate::runtime::RuntimeSessionService;
use crate::storage::local_assignment::{
    LocalAssignmentCheckpoint, LocalAssignmentReservationRequest, LocalSessionAssignmentRepository,
    default_local_assignment_directory,
};
use crate::storage::snapshot::SnapshotRepository;
use crate::storage::transcript::AgentTranscriptStore;
use mez_agent::transcript::{TranscriptContextEvent, TranscriptNativeInputEvent};
use mez_mux::{layout::Size, session::Session};
use std::path::Path;

const CHILD_ROOT: &str = "MEZ_TEST_HOSTED_NATIVE_CRASH_ROOT";
const MODE: &str = "MEZ_TEST_HOSTED_NATIVE_CRASH_POINT";

fn config(path: &Path) -> crate::host::router::HostSessionRouterConfig {
    let mut config = test_config(path);
    config.config_layers[0].text = "[agents]\ndefault_provider=\"offline\"\ndefault_model_profile=\"default\"\nshell_mode=\"native\"\n[providers.offline]\nkind=\"openai-compatible\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[\"test\"]\n[model_profiles.default]\nprovider=\"offline\"\nmodel=\"test\"\n[permissions]\napproval_policy=\"ask\"\nsandbox=\"policy-only\"\n".into();
    config
}

fn counts(path: &Path) -> (usize, usize) {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT count(*) FILTER (WHERE key GLOB 'c1:*'), count(*) FILTER (WHERE key GLOB 'k1:*') FROM records",
            [],
            |r| Ok((r.get::<_, u32>(0)? as usize, r.get::<_, u32>(1)? as usize)),
        )
        .unwrap()
}

/// Exercise the actor's actual registration worker while keeping the child
/// outside the provider loop. Exit at the selected durable boundary, with no
/// orderly shutdown, final checkpoint, or destructor-based settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_native_crash_child() {
    let Some(path) = std::env::var_os(CHILD_ROOT) else {
        return;
    };
    let mode = std::env::var(MODE).unwrap();
    let config = config(Path::new(&path));
    let size = Size::new(80, 24).unwrap();
    let session = Session::new_default(config.shell, size).unwrap();
    let id = session.id.to_string();
    let dir = config.config_root;
    let mut service =
        RuntimeSessionService::with_event_log(session, dir.join("child.sock"), 100, 1024, 4096)
            .unwrap();
    service.set_config_root(dir.clone());
    let transcripts = AgentTranscriptStore::under_config_root(&dir);
    transcripts.initialize(100).unwrap();
    service.set_agent_transcript_store(transcripts);
    service.initialize_native_custody_metadata().unwrap();
    service.replace_config_layers(config.config_layers).unwrap();
    let primary = service.attach_primary("original", true, size, 120).unwrap();
    let sender = service
        .message_service_mut()
        .register_agent(None, None, "raw", vec![]);
    let db = custody_root_for_tests(&dir, &id);
    let root = MmpCustodyRoot::open_registered(
        db.clone(),
        id.clone(),
        Default::default(),
        Handle::current(),
        Default::default(),
    );
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let (_handle, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    actor.register_message_custody(root.clone()).unwrap();
    actor
        .enable_message_payload_spill(Default::default())
        .unwrap();
    let assignments =
        LocalSessionAssignmentRepository::new(default_local_assignment_directory(&dir));
    let snapshots = SnapshotRepository::new(dir.join("host-checkpoints"));
    let pending = assignments
        .reserve_pending(LocalAssignmentReservationRequest {
            session_id: id.clone(),
            name: "crash".into(),
            default_for_host: true,
            now_unix_seconds: 100,
        })
        .unwrap();
    let first = actor
        .initial_host_checkpoint(snapshots.clone(), "host-mmp-initial".into())
        .await
        .unwrap();
    let active = assignments
        .activate_with_checkpoint(
            &pending,
            LocalAssignmentCheckpoint {
                session_id: id.clone(),
                snapshot_id: first.id,
                snapshot_version: first.version,
                recorded_at_unix_seconds: 100,
            },
        )
        .unwrap();
    actor
        .bind_hosted_layout(
            assignments.clone(),
            snapshots.clone(),
            active.boot_generation,
        )
        .unwrap();
    let mut peers = Vec::new();
    for pane in ["%1", "%2"] {
        if pane == "%2" {
            actor
                .service
                .session_mut_for_tests()
                .new_window(&primary, "new native", true)
                .unwrap();
        }
        actor
            .service
            .session_mut_for_tests()
            .set_pane_live_state(pane, false)
            .unwrap();
        actor
            .service
            .agent_shell_store_mut()
            .enter_or_resume(pane)
            .unwrap();
        actor
            .service
            .execute_agent_shell_command(&primary, "original task")
            .unwrap();
        // Each private archive must exist even when no peer input has been
        // committed yet. Keep the original frontier in the binding checkpoint.
        let shell = actor.service.agent_shell_store().get(pane).unwrap();
        actor
            .service
            .agent_transcript_store()
            .unwrap()
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: shell.session_id.clone(),
                sequence: 1,
                created_at_unix_seconds: 100,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: format!("original-{pane}"),
                agent_id: format!("agent-{pane}"),
                pane_id: pane.into(),
                content: "original task".into(),
            })
            .unwrap();
        actor
            .service
            .agent_shell_store_mut()
            .record_transcript_entries(pane, 1)
            .unwrap();
        let peer = actor
            .service
            .message_service()
            .registered_identity(&mez_core::ids::AgentId::opaque(format!("agent-{pane}")).unwrap())
            .unwrap()
            .clone();
        actor
            .service
            .message_service_mut()
            .subscribe(&peer.agent_id)
            .unwrap();
        actor.service.checkpoint_agent_session_metadata().unwrap();
        // The child drives custody directly instead of running the side-effect
        // loop. Publish the real coalesced metadata before requesting the fence.
        let transition = actor.service.drain_transcript_persistence_transition();
        let mut published = false;
        for effect in transition.side_effects {
            if let crate::runtime::RuntimeSideEffect::PersistAgentSessionMetadata {
                store,
                mezzanine_session_id,
                records,
                ..
            } = effect
            {
                assert_eq!(mezzanine_session_id, id);
                store
                    .save_agent_session_metadata_checkpoint(&id, &records)
                    .unwrap();
                published = true;
            }
        }
        assert!(published);
        for _ in 0..12 {
            actor.pump_message_custody_for_crash_test();
            actor.observe_message_custody_for_tests().await.unwrap();
            if actor
                .service
                .message_service()
                .native_continuity_is_recorded(&peer.agent_id)
            {
                break;
            }
        }
        assert!(
            actor
                .service
                .message_service()
                .native_continuity_is_recorded(&peer.agent_id)
        );
        peers.push(peer);
    }
    let mut mail = envelope(&sender, &peers[1], "first-after-registration");
    mail.payload = "first hosted occurrence".into();
    mail.ttl_ms = None;
    if mode != "unread" {
        mail.recipient = Recipient::Role(peers[0].role.clone().unwrap());
    }
    let service = actor.service.message_service_mut();
    let ticket = service
        .prepare_acceptance(
            &sender.agent_id,
            mail,
            MessageScope::Session,
            101,
            4096,
            None,
        )
        .unwrap();
    assert_eq!(ticket.sequence(), 1);
    root.start(service, &ticket, None).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(service, None).unwrap();
    if mode == "current" {
        let a = assignments.get(&id).unwrap().unwrap();
        let state = actor
            .initial_host_checkpoint(snapshots, "host-mmp-current".into())
            .await
            .unwrap();
        assignments
            .update_checkpoint(
                &id,
                a.boot_generation,
                a.assignment_generation,
                LocalAssignmentCheckpoint {
                    session_id: id.clone(),
                    snapshot_id: state.id,
                    snapshot_version: state.version,
                    recorded_at_unix_seconds: 102,
                },
                102,
            )
            .unwrap();
    }
    let path = db.join("custody.sqlite");
    if mode != "unread" {
        for _ in 0..16 {
            actor.pump_message_custody_for_crash_test();
            actor.observe_message_custody_for_tests().await.unwrap();
            if counts(&path).0 == 1 {
                break;
            }
        }
    }
    assert_eq!(counts(&path), (usize::from(mode != "unread"), 0));
    std::process::exit(0);
}

fn events(store: &AgentTranscriptStore, cid: &str) -> Vec<TranscriptNativeInputEvent> {
    store
        .inspect(cid)
        .unwrap()
        .into_iter()
        .filter_map(
            |row| match TranscriptContextEvent::from_transcript_content(&row.content) {
                Some(TranscriptContextEvent::NativePeerMessage { event }) => {
                    assert_eq!(event.source.native_owner.conversation_id(), cid);
                    Some(*event)
                }
                _ => None,
            },
        )
        .collect()
}

async fn recover(mode: &str) {
    let fixture = Fixture::new(true);
    let output = tokio::time::timeout(
        Duration::from_secs(45),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::async_runtime::mmp_custody::tests::hosted_crash::hosted_native_crash_child",
                "--nocapture",
            ])
            .env(CHILD_ROOT, &fixture.path)
            .env(MODE, mode)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = config(&fixture.path);
    let dir = config.config_root.clone();
    let router = offline_custody_router(config);
    router.reconcile_startup().unwrap();
    let assignments = router.list_recoverable_local_assignments().unwrap();
    assert_eq!(assignments.len(), 1);
    let id = &assignments[0].session_id;
    let checkpoint = assignments[0].checkpoint.as_ref().unwrap();
    let payload = SnapshotRepository::new(dir.join("host-checkpoints"))
        .inspect_payload(&checkpoint.snapshot_id)
        .unwrap();
    let state = payload.message_state.unwrap();
    assert_eq!(state.next_sequence, if mode == "current" { 2 } else { 1 });
    let data = state.storage_snapshot.unwrap();
    assert_eq!(data.native.len(), 2);
    if mode == "current" {
        assert_eq!(data.sources[0].recipient_bindings.len(), 2);
    }
    let db = custody_root_for_tests(&dir, id).join("custody.sqlite");
    let transcripts = AgentTranscriptStore::under_config_root(&dir);
    let (_, rows) = transcripts.capture_native_session_metadata(id).unwrap();
    assert_eq!(rows.len(), 2);
    let inspect = || {
        rows.iter()
            .flat_map(|r| events(&transcripts, &r.conversation_id))
            .collect::<Vec<_>>()
    };
    let prior = inspect();
    assert_eq!(prior.len(), usize::from(mode != "unread"));
    let restored = router.resolve_local(Some(id), "primary").await.unwrap();
    assert_eq!(&restored.session_id, id);
    let total = if mode == "unread" { 1 } else { 2 };
    let settled = tokio::time::timeout(Duration::from_secs(12), async {
        while counts(&db) != (total, total) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    router
        .shutdown_all(true, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(settled.is_ok(), "{mode}: {:?}", counts(&db));
    let delivered = inspect();
    assert_eq!(delivered.len(), total);
    assert!(prior.iter().all(|e| delivered.contains(e)));
    // Count only qualified source-bound ACKs; a second row for the same
    // recipient or an unrelated occurrence cannot satisfy this check.
    let store =
        MmpCustodyStore::open_existing(&custody_root_for_tests(&dir, id), id, Default::default())
            .unwrap();
    let history = store
        .fold_custody_history(mez_agent::messaging::MessageAcceptanceDecodeLimits {
            payload_bytes: 1024 * 1024,
            auxiliary_bytes: 512 * 1024,
            recipient_count: 4096,
            recipient_bytes: 1024 * 1024,
        })
        .unwrap();
    assert_eq!(history.acknowledgements.len(), total);
    assert!(history.terminal_observations.is_empty());
    for event in &delivered {
        let source = &event.source;
        assert_eq!(source.message_sequence, 1);
        assert!(history.acknowledgements.iter().any(|ack| {
            ack.sequence == source.message_sequence
                && ack.binding_index == source.binding_index
                && ack.offered_at_ms == source.offered_at_ms
        }));
        assert_eq!(source.store_id, data.binding.as_ref().unwrap().store_id);
        assert_eq!(source.source_sha256, delivered[0].source.source_sha256);
        assert!(event.content.contains("first hosted occurrence"));
        assert!(
            data.native
                .iter()
                .any(|n| n.agent_id == source.recipient && n.owner == source.native_owner)
        );
    }
    if total == 2 {
        assert_ne!(
            delivered[0].source.binding_index,
            delivered[1].source.binding_index
        );
        assert_ne!(delivered[0].source.recipient, delivered[1].source.recipient);
    } else {
        assert_eq!(delivered[0].source.recipient, "agent-%2");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_local_restart_first_unread_native_window() {
    recover("unread").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_local_restart_partial_native_fanout() {
    recover("lagging").await;
    recover("current").await;
}
