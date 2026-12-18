//! Actual registered root, owned worker loss and clock-qualified source custody.

use super::*;

fn registered_root(fixture: &Fixture, limits: CustodyStoreLimits) -> MmpCustodyRoot {
    MmpCustodyRoot::construct_policy(
        Destination {
            clock_source: Default::default(),
            root: fixture.path.clone(),
            owner: "original-session".into(),
            limits,
        },
        Handle::current(),
        true,
        Some(fixture.probe.clone()),
        None,
    )
}

/// The stage, one chunk and commit marker fit exactly, but even the first
/// recipient journal would be impossible. Refuse before staging instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_acceptance_leaves_room_for_recipient_settlement() {
    let fixture = Fixture::new(true);
    let root = registered_root(
        &fixture,
        CustodyStoreLimits {
            records: 3,
            ..Default::default()
        },
    );
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let (mut service, sender, target, _) = fixture_service();
    root.configure_payload_spill(&mut service, Default::default())
        .unwrap();
    let mut original = envelope(&sender, &target, "last-row");
    original.payload = "pending".into();
    let ticket = service
        .prepare_acceptance(
            &sender.agent_id,
            original,
            MessageScope::Session,
            0,
            4096,
            None,
        )
        .unwrap();
    let before = fixture.disk();
    root.start(&mut service, &ticket, None).unwrap();
    let status = root.observe().await.unwrap();
    let CustodyWorkerStatus::RetryAt(due) = status else {
        panic!("accepted without settlement headroom: {status:?}");
    };
    assert!(root.joined_quota_refusal());
    assert_eq!(fixture.disk(), before);
    provide_record_capacity(&root, 9).await;
    assert!(root.retry(&mut service, due).unwrap());
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(&mut service, None).unwrap();
    assert_eq!(
        service.storage_usage().unwrap().unwrap().pending_messages,
        1
    );
}

/// A later registration must not spend the space promised to a pending
/// recipient. After its real ACK the same registration can proceed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_native_interval_preserves_existing_settlement_space() {
    let fixture = Fixture::new(true);
    let root = registered_root(
        &fixture,
        CustodyStoreLimits {
            records: 9,
            ..Default::default()
        },
    );
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let (mut service, sender, target, _) = fixture_service();
    root.configure_payload_spill(&mut service, Default::default())
        .unwrap();
    service
        .require_native_continuity(root.storage_scope())
        .unwrap();
    service.subscribe(&target.agent_id).unwrap();
    let mut original = envelope(&sender, &target, "reserved");
    original.payload = "holder".into();
    original.ttl_ms = None;
    let ticket = service
        .prepare_acceptance(
            &sender.agent_id,
            original,
            MessageScope::Session,
            0,
            4096,
            None,
        )
        .unwrap();
    root.start(&mut service, &ticket, None).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(&mut service, None).unwrap();
    assert_eq!(
        service
            .receive_subscribed(&target.agent_id, 0, 1)
            .unwrap()
            .messages
            .len(),
        1
    );
    let peer = service.register_agent(None, None, "later", vec![]);
    let registration = service.capture_sender_registration(&peer.agent_id).unwrap();
    service
        .bind_native_conversation(&registration, "later", &Default::default())
        .unwrap();
    let before = fixture.disk();
    root.start_native_continuity(&service, &peer.agent_id)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::NativeContinuityAwaitingAdoption
    );
    assert!(
        !root.adopt_native_continuity(&mut service).unwrap(),
        "registration spent reserved settlement space"
    );
    assert_eq!(fixture.disk(), before);
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let ack = service
        .prepare_acknowledgement(&target.agent_id, 1, 512 * 1024)
        .unwrap()
        .unwrap();
    root.start_acknowledgement(&mut service, &ack).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AcknowledgementAwaitingAdoption
    );
    root.adopt_acknowledgement(&mut service).unwrap();
    root.start_native_continuity(&service, &peer.agent_id)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::NativeContinuityAwaitingAdoption
    );
    assert!(root.adopt_native_continuity(&mut service).unwrap());
    assert_eq!(fixture.disk().1, 6);
}

/// A single-recipient charge would fit the row case. The full audience does
/// not. Separately constrain logical and pager space with spare row capacity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_settlement_checks_fanout_bytes_and_pages_before_staging() {
    for limits in [
        CustodyStoreLimits {
            records: 14,
            ..Default::default()
        },
        CustodyStoreLimits {
            logical_bytes: 48 * 1024,
            ..Default::default()
        },
        CustodyStoreLimits {
            database_pages: 32,
            ..Default::default()
        },
    ] {
        let fixture = Fixture::new(true);
        let root = registered_root(&fixture, limits);
        assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
        let (mut service, sender, target, _) = fixture_service();
        service.register_agent(None, None, "other", vec![]);
        root.configure_payload_spill(&mut service, Default::default())
            .unwrap();
        let mut original = envelope(&sender, &target, "fanout");
        original.payload = "pending".into();
        original.recipient = Recipient::Session;
        let ticket = service
            .prepare_acceptance(
                &sender.agent_id,
                original,
                MessageScope::Session,
                0,
                4096,
                None,
            )
            .unwrap();
        let before = fixture.disk();
        root.start(&mut service, &ticket, None).unwrap();
        assert!(matches!(
            root.observe().await.unwrap(),
            CustodyWorkerStatus::RetryAt(_)
        ));
        assert!(root.joined_quota_refusal());
        assert_eq!(fixture.disk(), before);
        drop(root);
        wait_until_unlocked(&fixture.path).await;
    }
}

/// Two originals plus two charges need 18 rows. The first ACK leaves seven
/// stored rows including the second original and six for its sole recipient.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_settlement_recomputes_pending_charge_after_guarded_ack() {
    let fixture = Fixture::new(true);
    let root = registered_root(
        &fixture,
        CustodyStoreLimits {
            records: 13,
            ..Default::default()
        },
    );
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let (mut service, sender, target, _) = fixture_service();
    root.configure_payload_spill(&mut service, Default::default())
        .unwrap();
    service.subscribe(&target.agent_id).unwrap();
    let mut original = envelope(&sender, &target, "first");
    original.payload = "holder".into();
    original.ttl_ms = None;
    let first = service
        .prepare_acceptance(
            &sender.agent_id,
            original.clone(),
            MessageScope::Session,
            0,
            4096,
            None,
        )
        .unwrap();
    root.start(&mut service, &first, None).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(&mut service, None).unwrap();
    assert_eq!(
        service
            .receive_subscribed(&target.agent_id, 0, 1)
            .unwrap()
            .messages
            .len(),
        1
    );
    original.id = "second".into();
    let second = service
        .prepare_acceptance(
            &sender.agent_id,
            original,
            MessageScope::Session,
            0,
            4096,
            None,
        )
        .unwrap();
    let before = fixture.disk();
    root.start(&mut service, &second, None).unwrap();
    assert!(matches!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::RetryAt(_)
    ));
    assert!(root.joined_quota_refusal());
    assert_eq!(fixture.disk(), before);
    let ack = service
        .prepare_acknowledgement(&target.agent_id, 1, 512 * 1024)
        .unwrap()
        .unwrap();
    root.start_acknowledgement(&mut service, &ack).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AcknowledgementAwaitingAdoption
    );
    root.adopt_acknowledgement(&mut service).unwrap();
    let CustodyWorkerStatus::RetryAt(due) = root.observe().await.unwrap() else {
        panic!("original not retained")
    };
    assert!(root.retry(&mut service, due).unwrap());
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(&mut service, None).unwrap();
    assert_eq!(fixture.disk().1, 7);
    let delivery = service.receive_subscribed(&target.agent_id, 0, 2).unwrap();
    assert_eq!(delivery.messages.len(), 1);
    assert_eq!(delivery.messages[0].envelope.id, "second");
}

/// Normal registered setup installs actual native elapsed time. Extreme wall
/// values cannot expire its source. An actual postcommit worker panic then
/// reconciles the same source after native clock failure: the root must retain
/// its original failed reader and positive write, never capture another epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elapsed_clock_registered_root_keeps_original_time_and_failed_reader_after_worker_loss() {
    let fixture = Fixture::new(true);
    let root = MmpCustodyRoot::construct_policy(
        Destination {
            clock_source: Default::default(),
            root: fixture.path.clone(),
            owner: "original-session".into(),
            limits: Default::default(),
        },
        Handle::current(),
        true,
        Some(fixture.probe.clone()),
        None,
    );
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let (mut service, sender, target, _) = fixture_service();
    root.configure_payload_spill(&mut service, Default::default())
        .unwrap();
    service.subscribe(&target.agent_id).unwrap();
    let scope = root.storage_scope();
    let before = service.storage_observation_time(scope, 0).unwrap();
    let mut original = envelope(&sender, &target, "elapsed-root");
    original.payload = "original clocked source".into();
    original.ttl_ms = Some(60_000);
    let healthy_ticket = service
        .prepare_acceptance(
            &sender.agent_id,
            original.clone(),
            MessageScope::Session,
            u64::MAX,
            4096,
            None,
        )
        .unwrap();
    root.start(&mut service, &healthy_ticket, None).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(&mut service, None).unwrap();
    assert_eq!(
        service
            .receive_subscribed(&target.agent_id, u64::MAX, 1)
            .unwrap()
            .messages
            .len(),
        1
    );
    original.id = "elapsed-root-lost-worker".into();
    let ticket = service
        .prepare_acceptance(
            &sender.agent_id,
            original.clone(),
            MessageScope::Session,
            u64::MAX,
            4096,
            None,
        )
        .unwrap();
    fixture
        .probe
        .panic_after_commit
        .store(true, Ordering::SeqCst);
    root.start(&mut service, &ticket, None).unwrap();
    let CustodyWorkerStatus::RetryAt(due) = root.observe().await.unwrap() else {
        panic!("actual postcommit join must fail")
    };
    let before_retry = fixture.disk();
    let clock_bytes: Vec<u8> = fixture
        .connection()
        .query_row("SELECT elapsed_clock FROM state", [], |row| row.get(0))
        .unwrap();
    // The only surviving store is on disk. Fail the root's actual original
    // reader through the same retained capability held by the canonical owner.
    let owner = root.0.ownership.lock().unwrap().as_ref().unwrap().clone();
    let mut store =
        MmpCustodyStore::open_existing(&fixture.path, "original-session", Default::default())
            .unwrap();
    {
        let _bound = owner.bind_store(&mut store).unwrap();
    }
    store.invalidate_elapsed_clock_for_tests();
    drop(store);
    assert!(service.storage_observation_time(scope, 0).is_err());
    assert!(root.retry(&mut service, due).unwrap());
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    let accepted = root.adopt(&mut service, None).unwrap();
    assert!(accepted.accepted);
    assert_eq!(
        fixture.disk(),
        before_retry,
        "reconciliation must not write a second clock/source"
    );
    assert_eq!(
        fixture
            .connection()
            .query_row::<Vec<u8>, _, _>("SELECT elapsed_clock FROM state", [], |row| row.get(0))
            .unwrap(),
        clock_bytes
    );
    assert!(
        service.storage_observation_time(scope, u64::MAX).is_err(),
        "worker loss replaced failed original clock"
    );
    assert!(service.receive_subscribed(&target.agent_id, 0, 1).is_err());
    assert!(
        service
            .prepare_acceptance(
                &sender.agent_id,
                envelope(&sender, &target, "forbidden"),
                MessageScope::Session,
                0,
                4096,
                None
            )
            .is_err()
    );
    root.request_stop();
    drop(root);
    drop(service);
    drop(owner);
    wait_until_unlocked(&fixture.path).await;
    let store =
        MmpCustodyStore::open_existing(&fixture.path, "original-session", Default::default())
            .unwrap();
    let (source, _, _) = store
        .read_accepted_source(
            accepted.sequence,
            mez_agent::messaging::MessageAcceptanceDecodeLimits {
                payload_bytes: 1024,
                auxiliary_bytes: 8192,
                recipient_count: 16,
                recipient_bytes: 8192,
            },
        )
        .unwrap();
    assert!(source.accepted_at_ms() >= before);
    assert_ne!(source.accepted_at_ms(), u64::MAX);
    assert!(source.custody_clock_domain().is_some());
}
