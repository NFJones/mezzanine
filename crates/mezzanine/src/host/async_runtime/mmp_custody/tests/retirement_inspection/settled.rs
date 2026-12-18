//! Terminal settlement is not an ACK: actual expiry and release precede removal.

use super::*;
use mez_agent::messaging::MessageServiceSnapshot;

type Rows = Vec<(String, Vec<u8>, Vec<u8>)>;

fn rows(fixture: &Fixture, predicate: &str) -> Rows {
    let connection = fixture.connection();
    let mut query = connection
        .prepare(&format!(
            "SELECT key,value,digest FROM records WHERE {predicate} ORDER BY key"
        ))
        .unwrap();
    query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

async fn scene(fixture: &Fixture) -> (MmpCustodyRoot, MessageService, MessageServiceSnapshot) {
    attributed_scene(fixture, false, false).await
}

async fn attributed_scene(
    fixture: &Fixture,
    native_sender: bool,
    native_recipient: bool,
) -> (MmpCustodyRoot, MessageService, MessageServiceSnapshot) {
    let root = fixture.root();
    root.observe().await.unwrap();
    let mut service = MessageService::with_limits(1, 4 * 1024 * 1024);
    let sender = service.register_agent(None, None, "sender", vec![]);
    let target = service.register_agent(None, None, "target", vec![]);
    root.configure_payload_spill(&mut service, Default::default())
        .unwrap();
    for (identity, native, conversation) in [
        (&sender, native_sender, "native-sender"),
        (&target, native_recipient, "native-recipient"),
    ] {
        if native {
            let registration = service
                .capture_sender_registration(&identity.agent_id)
                .unwrap();
            service
                .bind_native_conversation(&registration, conversation, &Default::default())
                .unwrap();
        }
    }
    let mut checkpoint = None;
    for first in [true, false] {
        let mut input = envelope(&sender, &target, if first { "expired" } else { "pending" });
        input.ttl_ms = if first { Some(5) } else { None };
        let ticket = service
            .prepare_acceptance(
                &sender.agent_id,
                input,
                MessageScope::Session,
                if first { 10 } else { 600017 },
                4096,
                None,
            )
            .unwrap();
        root.start(&mut service, &ticket, None).unwrap();
        root.observe().await.unwrap();
        root.adopt(&mut service, None).unwrap();
        if first {
            root.start_checkpoint(&service).unwrap();
            root.observe().await.unwrap();
            let (snapshot, lease) = root.adopt_checkpoint().unwrap();
            checkpoint = Some(snapshot);
            drop(lease);
            let expiry = service
                .prepare_storage_expiry(root.storage_scope(), 16, 8 * 1024 * 1024)
                .unwrap()
                .unwrap();
            root.start_terminal(&mut service, &expiry).unwrap();
            root.observe().await.unwrap();
            assert_eq!(root.adopt_terminal(&mut service).unwrap(), 1);
            let release = service
                .prepare_storage_horizon_release(root.storage_scope(), 600016, 8 * 1024 * 1024)
                .unwrap()
                .unwrap();
            root.start_terminal(&mut service, &release).unwrap();
            root.observe().await.unwrap();
            assert_eq!(root.adopt_terminal(&mut service).unwrap(), 1);
        }
    }
    (root, service, checkpoint.unwrap())
}

fn recover(fixture: &Fixture, checkpoint: MessageServiceSnapshot) -> MmpCustodyRoot {
    MmpCustodyRoot::recover(
        fixture.path.clone(),
        "original-session".into(),
        Default::default(),
        Handle::current(),
        CustodyRecoveryRequest {
            checkpoint: Some(checkpoint),
            limits: Default::default(),
            retention_messages: 16,
            retention_bytes: 4 * 1024 * 1024,
        },
    )
}

/// A genuine released terminal source can lose its payload without becoming an
/// ACK or an empty message. The old checkpoint still reconstructs only later mail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_settled_reclamation_preserves_release_and_cold_pending_mail() {
    let fixture = Fixture::new(true);
    let (root, service, checkpoint) = scene(&fixture).await;
    let untouched = rows(&fixture, "key NOT GLOB 'a1:0000000000000001:*'");
    let original = rows(&fixture, "1");
    root.start_acknowledged_source_reclamation(&service, 1, 128 * 1024, 256 * 1024)
        .unwrap();
    root.observe().await.unwrap();
    assert!(
        root.finish_retirement_inspection(&service)
            .unwrap()
            .is_none()
    );
    assert_eq!(rows(&fixture, "1"), original);
    root.start_settled_source_reclamation(&service, 1, 128 * 1024, 256 * 1024)
        .unwrap();
    root.observe().await.unwrap();
    let retired = root.finish_retirement_inspection(&service).unwrap();
    let changed = rows(&fixture, "key GLOB 'a1:0000000000000001:*'");
    let preserved = rows(&fixture, "key NOT GLOB 'a1:0000000000000001:*'");
    drop((retired, root, service));
    wait_until_unlocked(&fixture.path).await;
    // Clean the task-owned root before the pre-fix desired-behavior assertion.
    if changed.len() != 1 || !changed[0].0.ends_with(":retired") {
        std::fs::remove_dir_all(&fixture.path).unwrap();
        assert!(!fixture.path.exists());
        panic!("actual expiry and horizon release must permit terminal payload retirement");
    }
    assert_eq!(preserved, untouched);
    assert_eq!(&changed[0].1[..8], b"MMPRET03");
    let root = recover(&fixture, checkpoint);
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::RecoveryAwaitingAdoption
    );
    let service = root.adopt_recovery().unwrap().into_service();
    assert_eq!(
        service.storage_usage().unwrap().unwrap().pending_messages,
        1
    );
    assert!(service.discover_agents().is_empty());
    root.start_checkpoint(&service).unwrap();
    root.observe().await.unwrap();
    let (snapshot, lease) = root.adopt_checkpoint().unwrap();
    drop(lease);
    let sources = snapshot.storage_snapshot.unwrap().sources;
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].sequence, 2);
    drop(service);
    cleanup(&fixture, root).await;
}

/// A native terminal slot never had canonical input. Retirement must prove its
/// actual release rather than inventing a c1 or ACK; cold recovery repeats the
/// check even with a lagging checkpoint and preserves the unread sibling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_settled_terminal_reclaims_only_payload_and_rechecks_release() {
    for (sender, recipient) in [(false, true), (true, false), (true, true)] {
        let fixture = Fixture::new(true);
        let (root, service, checkpoint) = attributed_scene(&fixture, sender, recipient).await;
        let other = rows(&fixture, "key NOT GLOB 'a1:0000000000000001:*'");
        root.start_settled_source_reclamation(&service, 1, 128 * 1024, 256 * 1024)
            .unwrap();
        root.observe().await.unwrap();
        assert!(
            root.finish_retirement_inspection(&service)
                .unwrap()
                .is_some()
        );
        drop((root, service));
        wait_until_unlocked(&fixture.path).await;
        assert_eq!(
            rows(&fixture, "key NOT GLOB 'a1:0000000000000001:*'"),
            other
        );
        let retired = rows(&fixture, "key GLOB 'a1:0000000000000001:*'");
        assert_eq!(retired.len(), 1);
        assert_eq!(&retired[0].1[..8], b"MMPRET04");
        let root = recover(&fixture, checkpoint.clone());
        assert_eq!(
            root.observe().await.unwrap(),
            CustodyWorkerStatus::RecoveryAwaitingAdoption,
            "{:?}",
            root.failure()
        );
        let service = root.adopt_recovery().unwrap().into_service();
        assert_eq!(
            service.storage_usage().unwrap().unwrap().pending_messages,
            1
        );
        assert!(service.discover_agents().is_empty());
        drop((root, service));
        wait_until_unlocked(&fixture.path).await;
        assert_eq!(
            fixture
                .connection()
                .execute("DELETE FROM records WHERE key GLOB 'r1:*'", [])
                .unwrap(),
            1
        );
        let root = recover(&fixture, checkpoint);
        assert_ne!(
            root.observe().await.unwrap(),
            CustodyWorkerStatus::RecoveryAwaitingAdoption
        );
        assert!(root.adopt_recovery().is_err());
        cleanup(&fixture, root).await;
    }
}

/// Physically committed retirement survives a lost worker result without live
/// replay. Missing release, expiry or changed-format evidence refuses cold open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_settled_reclamation_worker_loss_and_cold_evidence_refusal() {
    for fault in ["none", "release", "expiry", "ack-format"] {
        let fixture = Fixture::new(true);
        let (root, service, checkpoint) = scene(&fixture).await;
        fixture
            .probe
            .panic_after_commit
            .store(true, Ordering::SeqCst);
        root.start_settled_source_reclamation(&service, 1, 128 * 1024, 256 * 1024)
            .unwrap();
        root.observe().await.unwrap();
        assert!(root.finish_retirement_inspection(&service).is_err());
        drop((root, service));
        wait_until_unlocked(&fixture.path).await;
        let connection = fixture.connection();
        match fault {
            "release" => {
                connection
                    .execute("DELETE FROM records WHERE key GLOB 'r1:*'", [])
                    .unwrap();
            }
            "expiry" => {
                connection
                    .execute("DELETE FROM records WHERE key GLOB 't1:*'", [])
                    .unwrap();
            }
            "ack-format" => {
                use sha2::{Digest, Sha256};
                let mut value = rows(&fixture, "key GLOB 'a1:0000000000000001:*'")[0]
                    .1
                    .clone();
                value[..8].copy_from_slice(b"MMPRET01");
                let digest = Sha256::digest(&value);
                connection.execute("UPDATE records SET value=?1,digest=?2 WHERE key='a1:0000000000000001:retired'", rusqlite::params![value, digest.as_slice()]).unwrap();
            }
            _ => (),
        }
        drop(connection);
        let before = rows(&fixture, "1");
        let root = recover(&fixture, checkpoint);
        let status = root.observe().await.unwrap();
        if fault == "none" {
            assert_eq!(status, CustodyWorkerStatus::RecoveryAwaitingAdoption);
            let service = root.adopt_recovery().unwrap().into_service();
            assert_eq!(
                service.storage_usage().unwrap().unwrap().pending_messages,
                1
            );
            drop(service);
        } else {
            assert_ne!(status, CustodyWorkerStatus::RecoveryAwaitingAdoption);
            assert!(root.adopt_recovery().is_err());
        }
        assert_eq!(rows(&fixture, "1"), before);
        cleanup(&fixture, root).await;
    }
}

/// Collateral source deletion must roll back even when the selected terminal
/// closure remains valid. An explicit repaired attempt retires only its source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_settled_reclamation_collateral_rollback_and_repair() {
    let fixture = Fixture::new(true);
    let (root, service, _) = scene(&fixture).await;
    let before = rows(&fixture, "1");
    fixture.connection().execute_batch("CREATE TRIGGER steal_pending AFTER INSERT ON records WHEN NEW.key='a1:0000000000000001:retired' BEGIN DELETE FROM records WHERE key GLOB 'a1:0000000000000002:*'; END;").unwrap();
    root.start_settled_source_reclamation(&service, 1, 128 * 1024, 256 * 1024)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::RetirementInspectionAwaitingAdoption
    );
    let Err(refusal) = root.finish_retirement_inspection(&service) else {
        panic!("collateral deletion must be refused");
    };
    // Finishing the failed write starts a real reopen. A fixture read or
    // schema write in that window can contend with SQLite initialization.
    root.observe().await.unwrap();
    let repair_gate_restored = matches!(
        &*root.0.state.lock().unwrap(),
        State::RetirementInspectionRefused { .. }
    );
    assert!(
        repair_gate_restored,
        "reopen must restore the original repair gate: refusal={refusal:?}; retained={:?}",
        root.failure().unwrap()
    );
    assert_eq!(rows(&fixture, "1"), before);
    fixture
        .connection()
        .execute_batch("DROP TRIGGER steal_pending")
        .unwrap();
    root.start_settled_source_reclamation(&service, 1, 128 * 1024, 256 * 1024)
        .unwrap();
    root.observe().await.unwrap();
    drop(
        root.finish_retirement_inspection(&service)
            .unwrap()
            .unwrap(),
    );
    assert_eq!(rows(&fixture, "key GLOB 'a1:0000000000000001:*'").len(), 1);
    drop(service);
    cleanup(&fixture, root).await;
}
