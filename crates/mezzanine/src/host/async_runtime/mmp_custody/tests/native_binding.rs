//! Native shell/source binding through the real runtime and SQLite worker.
//!
//! Reusable pane/agent IDs are held constant while actual conversation bindings
//! change. No provider, saved bearer or fabricated storage receipt is involved.

use super::*;
use crate::runtime::RuntimeSessionService;
use mez_agent::messaging::{MessageAcceptanceDecodeLimits, MessageNativeOwner};
use mez_core::ids::PaneId;

/// Constructs a real native shell under the actual fixture layout and enables
/// the same internal fresh-root policy as the actor before capturing ownership.
async fn native_runtime(
    fixture: &Fixture,
) -> (
    MmpCustodyRoot,
    RuntimeSessionService,
    SenderIdentity,
    SenderIdentity,
) {
    let root = fixture.root();
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let target = service
        .ensure_runtime_message_identity(
            "agent-%1",
            PaneId::opaque("%1"),
            "agent",
            &["agent-harness"],
            10,
        )
        .unwrap();
    service
        .message_service_mut()
        .subscribe(&target.agent_id)
        .unwrap();
    let sender = service
        .message_service_mut()
        .register_agent(None, None, "raw", vec![]);
    root.configure_payload_spill(service.message_service_mut(), Default::default())
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    (root, service, sender, target)
}

/// Observes only an actual runtime-qualified association, without granting any
/// sender/application permission from the returned descriptive fields.
fn native_owner(service: &RuntimeSessionService, target: &SenderIdentity) -> MessageNativeOwner {
    let messages = service.message_service();
    let token = messages
        .capture_sender_registration(&target.agent_id)
        .unwrap();
    messages
        .native_owner_for_registration(
            &token,
            &service
                .agent_shell_store()
                .get("%1")
                .unwrap()
                .native_message_incarnation,
        )
        .unwrap()
        .clone()
}

/// Reads verified quarantined original bytes from the generated store for
/// assertions only; this secondary forensic connection never writes or adopts.
fn disk_owner(fixture: &Fixture, seq: u64) -> MessageNativeOwner {
    let store = MmpCustodyStore::open(&fixture.path, "original-session").unwrap();
    let (source, _, _) = store
        .read_accepted_source(
            seq,
            MessageAcceptanceDecodeLimits {
                payload_bytes: 1024 * 1024,
                auxiliary_bytes: 8 * 1024 * 1024,
                recipient_count: 40_000,
                recipient_bytes: 8 * 1024 * 1024,
            },
        )
        .unwrap();
    assert!(source.has_native_binding_record());
    source.native_recipient(0).unwrap().clone()
}

/// A stale checkpoint can name X at the same registration floor used by Y's
/// later accepted original. The actual source freezes Y before I/O; returning
/// the live pane to X while that worker is gated cannot rewrite it or expose
/// Y's mail to X. This establishes source attribution, not cold restart adoption.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_native_source_preserves_new_binding_against_stale_checkpoint_labels() {
    let fixture = Fixture::new(false);
    let (root, mut service, sender, target) = native_runtime(&fixture).await;
    let original_shell = service.agent_shell_store().get("%1").unwrap().clone();
    let checkpoint = service.message_service().snapshot_state().unwrap();
    let owner_x = native_owner(&service, &target);
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "conversation-y", 0)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    let owner_y = native_owner(&service, &target);
    assert_ne!(owner_x, owner_y);
    assert_eq!(service.message_service().next_message_sequence(), 1);
    assert_eq!(
        checkpoint
            .registration_floors
            .as_ref()
            .unwrap()
            .iter()
            .find(|r| r.recipient == target.agent_id.as_str())
            .unwrap()
            .registered_after_sequence,
        0
    );
    let mut original = envelope(&sender, &target, "owned-by-y");
    original.ttl_ms = None;
    let ticket = service
        .message_service_mut()
        .prepare_acceptance(
            &sender.agent_id,
            original,
            MessageScope::Session,
            100,
            4096,
            None,
        )
        .unwrap();
    root.start(service.message_service_mut(), &ticket, None)
        .unwrap();
    fixture.probe.started.notified().await;
    service
        .agent_shell_store_mut()
        .restore_session("%1", original_shell)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert_eq!(native_owner(&service, &target), owner_x);
    fixture.probe.release();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(service.message_service_mut(), None).unwrap();
    assert_eq!(disk_owner(&fixture, ticket.sequence()), owner_y);
    assert!(
        service
            .message_service()
            .receive_subscribed(&target.agent_id, 101, 10)
            .unwrap()
            .messages
            .is_empty()
    );
    assert_eq!(
        service
            .message_service()
            .subscription(&target.agent_id)
            .unwrap()
            .last_sequence,
        0
    );
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
}

/// Independent same-conversation resume changes the actual shell incarnation,
/// while exact transaction rollback restores its original one. Both paths use
/// real shell operations and the same unchanged MMP registration and source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_independent_resume_cannot_inherit_native_mail_but_exact_rollback_can() {
    let fixture = Fixture::new(true);
    let (root, mut service, sender, target) = native_runtime(&fixture).await;
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let project = fixture.path.join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join(".mezzanine")).unwrap();
    let overlay = project.join(".mezzanine/config.toml");
    std::fs::write(&overlay, "[agents\n").unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(project.clone(), TrustDecision::Trusted, None)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", project);
    let transcript =
        crate::storage::transcript::AgentTranscriptStore::new(fixture.path.join("transcripts"));
    service.set_agent_transcript_store(transcript.clone());
    let original_shell = service.agent_shell_store().get("%1").unwrap().clone();
    let original_owner = native_owner(&service, &target);
    let mut original = envelope(&sender, &target, "original-native");
    original.ttl_ms = None;
    original.payload = "durable original awaiting overlay repair".into();
    let ticket = service
        .message_service_mut()
        .prepare_acceptance(
            &sender.agent_id,
            original,
            MessageScope::Session,
            100,
            4096,
            None,
        )
        .unwrap();
    root.start(service.message_service_mut(), &ticket, None)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(service.message_service_mut(), None).unwrap();
    let source = service
        .message_service()
        .next_native_input_lookup(None)
        .unwrap()
        .unwrap();
    assert_eq!(source.sequence(), ticket.sequence());
    assert!(source.resident_envelope().is_ok());
    root.start_native_input(service.message_service(), source.clone(), transcript, None)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::NativeInputAwaitingAdoption
    );
    assert!(matches!(
        root.adopt_native_input(service.message_service()).unwrap(),
        mez_agent::messaging::MessageNativeInputObservation::Absent
    ));
    assert!(!service.activate_native_input_absence(&source, 101).unwrap());
    assert!(
        service
            .pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join(" ")
            .contains("project overlay unavailable")
    );
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert_eq!(
        service
            .message_service()
            .subscription(&target.agent_id)
            .unwrap()
            .last_sequence,
        0
    );
    let before = fixture.disk();

    service
        .agent_shell_store_mut()
        .bind_conversation("%1", &original_shell.session_id, 0)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert_ne!(native_owner(&service, &target), original_owner);
    std::fs::write(
        &overlay,
        format!(
            "version = {}\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    assert!(
        !service
            .activate_native_input_absence(&source, 1101)
            .unwrap()
    );
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert!(
        service
            .message_service()
            .receive_subscribed(&target.agent_id, 101, 1)
            .unwrap()
            .messages
            .is_empty()
    );
    assert_eq!(
        service.message_service().next_message_sequence(),
        ticket.sequence() + 1
    );
    service
        .agent_shell_store_mut()
        .restore_session("%1", original_shell)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert_eq!(native_owner(&service, &target), original_owner);
    assert_eq!(
        service
            .message_service()
            .receive_subscribed(&target.agent_id, 102, 1)
            .unwrap()
            .messages[0]
            .envelope
            .id,
        "original-native"
    );
    assert_eq!(disk_owner(&fixture, ticket.sequence()), original_owner);
    assert_eq!(fixture.disk(), before);
}

/// Temporary ephemeral work suspends its actual parent's native delivery. It
/// cannot consume or retire the parent's stored original; exact restoration
/// reopens the same source without copying it into a temporary conversation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_ephemeral_binding_suspends_parent_mail_without_retiring_it() {
    let fixture = Fixture::new(true);
    let (root, mut service, sender, target) = native_runtime(&fixture).await;
    let original_shell = service.agent_shell_store().get("%1").unwrap().clone();
    let original_owner = native_owner(&service, &target);
    let mut original = envelope(&sender, &target, "parent-mail");
    original.ttl_ms = None;
    let ticket = service
        .message_service_mut()
        .prepare_acceptance(
            &sender.agent_id,
            original,
            MessageScope::Session,
            100,
            4096,
            None,
        )
        .unwrap();
    root.start(service.message_service_mut(), &ticket, None)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(service.message_service_mut(), None).unwrap();
    service
        .agent_shell_store_mut()
        .bind_ephemeral_conversation_with_lineage("%1", "temporary", 0, None)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert_eq!(native_owner(&service, &target), original_owner);
    assert!(
        service
            .message_service()
            .receive_subscribed(&target.agent_id, 101, 1)
            .unwrap()
            .messages
            .is_empty()
    );
    assert_eq!(
        service
            .message_service_mut()
            .settle_delivery_outcomes_at(102)
            .unwrap(),
        0
    );
    assert_eq!(
        service
            .message_service()
            .storage_usage()
            .unwrap()
            .unwrap()
            .pending_messages,
        1
    );
    service
        .agent_shell_store_mut()
        .restore_session("%1", original_shell)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert_eq!(
        service
            .message_service()
            .receive_subscribed(&target.agent_id, 103, 1)
            .unwrap()
            .messages[0]
            .envelope
            .id,
        "parent-mail"
    );
}

/// A parent replacement may occur before the next native association refresh.
/// Neither its predecessor's cached conversation nor an unrelated transcript
/// seed proves the new durable parent. Such first-observed ephemeral work stays
/// unavailable until the actual parent returns; accepted ownership is never
/// inferred from history ancestry or stale public registration labels.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ephemeral_first_observation_cannot_inherit_stale_parent_or_transcript_seed() {
    for keep_previous in [true, false] {
        let fixture = Fixture::new(true);
        let (root, mut service, sender, target) = native_runtime(&fixture).await;
        if !keep_previous {
            service
                .message_service_mut()
                .reconcile_native_conversations(&[])
                .unwrap();
        }
        service
            .agent_shell_store_mut()
            .bind_conversation("%1", "new-parent", 0)
            .unwrap();
        let parent = service.agent_shell_store().get("%1").unwrap().clone();
        service
            .agent_shell_store_mut()
            .bind_ephemeral_conversation_with_lineage_and_transcript_source(
                "%1",
                "temporary",
                0,
                None,
                Some("unrelated-history-seed".into()),
                0,
            )
            .unwrap();
        service.refresh_native_message_bindings().unwrap();
        service.refresh_native_message_bindings().unwrap();
        assert_eq!(
            native_owner(&service, &target).conversation_id(),
            "temporary",
            "first-observed ephemeral binding must not invent its durable parent"
        );
        let mut mail = envelope(&sender, &target, "wait-for-real-parent");
        mail.ttl_ms = None;
        assert!(
            service
                .message_service_mut()
                .prepare_acceptance(
                    &sender.agent_id,
                    mail.clone(),
                    MessageScope::Session,
                    100,
                    4096,
                    None
                )
                .is_err()
        );
        assert_eq!(service.message_service().next_message_sequence(), 1);
        assert_eq!(fixture.disk(), (0, 0));
        service
            .agent_shell_store_mut()
            .restore_session("%1", parent)
            .unwrap();
        service.refresh_native_message_bindings().unwrap();
        assert_eq!(
            native_owner(&service, &target).conversation_id(),
            "new-parent"
        );
        let ticket = service
            .message_service_mut()
            .prepare_acceptance(
                &sender.agent_id,
                mail,
                MessageScope::Session,
                100,
                4096,
                None,
            )
            .unwrap();
        root.start(service.message_service_mut(), &ticket, None)
            .unwrap();
        assert_eq!(
            root.observe().await.unwrap(),
            CustodyWorkerStatus::AwaitingAdoption
        );
        root.adopt(service.message_service_mut(), None).unwrap();
        assert_eq!(
            disk_owner(&fixture, ticket.sequence()).conversation_id(),
            "new-parent"
        );
    }
}

/// The actual shell-derived native tuple survives a verified cold checkpoint
/// while raw registration metadata is excluded. Saved namespace bytes are inert:
/// ordinary snapshot restore still cannot create the original shell/registration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_native_checkpoint_captures_shell_namespace_without_restore_authority() {
    let fixture = Fixture::new(true);
    let (root, mut service, sender, target) = native_runtime(&fixture).await;
    let owner = native_owner(&service, &target);
    let ticket = service
        .message_service_mut()
        .prepare_acceptance(
            &sender.agent_id,
            envelope(&sender, &target, "native-checkpoint"),
            MessageScope::Session,
            100,
            4096,
            None,
        )
        .unwrap();
    root.start(service.message_service_mut(), &ticket, None)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    root.adopt(service.message_service_mut(), None).unwrap();
    service
        .message_service_mut()
        .release_stored_payload(ticket.sequence(), root.storage_scope())
        .unwrap();
    let before = service.message_service().storage_usage().unwrap();
    let disk = fixture.disk();
    root.start_checkpoint(service.message_service()).unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::SnapshotAwaitingAdoption
    );
    let (snapshot, lease) = root.adopt_checkpoint().unwrap();
    let data = snapshot.storage_snapshot.as_ref().unwrap();
    assert_eq!(data.native.len(), 1);
    assert_eq!(data.native[0].owner, owner);
    assert_eq!(data.native[0].agent_id, target.agent_id.as_str());
    assert_eq!(snapshot.registered_agents.len(), 1);
    assert!(MessageService::from_snapshot_state(&snapshot).is_err());
    drop(lease);
    assert_eq!(fixture.disk(), disk);
    assert_eq!(service.message_service().storage_usage().unwrap(), before);
}

/// Actual runtime/native binding and SQLite receipt qualification must agree on
/// sender ownership. An independent same-conversation resume keeps public fields
/// unchanged but cannot claim the old stored receipt; exact transactional shell
/// rollback regains only its own original receipt without another disk write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_native_sender_rebind_cannot_claim_prior_stored_duplicate() {
    let fixture = Fixture::new(true);
    let (root, mut service, raw, native) = native_runtime(&fixture).await;
    let shell = service.agent_shell_store().get("%1").unwrap().clone();
    let original = envelope(&native, &raw, "original-native-sender");
    let ticket = service
        .message_service_mut()
        .prepare_acceptance(
            &native.agent_id,
            original.clone(),
            MessageScope::Session,
            100,
            4096,
            None,
        )
        .unwrap();
    root.start(service.message_service_mut(), &ticket, None)
        .unwrap();
    assert_eq!(
        root.observe().await.unwrap(),
        CustodyWorkerStatus::AwaitingAdoption
    );
    let accepted = root.adopt(service.message_service_mut(), None).unwrap();
    let disk = fixture.disk();
    assert_eq!(
        service
            .message_service_mut()
            .storage_qualified_duplicate(
                &native.agent_id,
                &original,
                root.storage_scope(),
                MessageScope::Session,
                101
            )
            .unwrap()
            .unwrap(),
        accepted
    );
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", &shell.session_id, 0)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert!(
        service
            .message_service_mut()
            .storage_qualified_duplicate(
                &native.agent_id,
                &original,
                root.storage_scope(),
                MessageScope::Session,
                102
            )
            .is_err()
    );
    service
        .agent_shell_store_mut()
        .restore_session("%1", shell)
        .unwrap();
    service.refresh_native_message_bindings().unwrap();
    assert_eq!(
        service
            .message_service_mut()
            .storage_qualified_duplicate(
                &native.agent_id,
                &original,
                root.storage_scope(),
                MessageScope::Session,
                103
            )
            .unwrap()
            .unwrap(),
        accepted
    );
    assert_eq!(fixture.disk(), disk);
    assert_eq!(service.message_service().next_message_sequence(), 2);
}

/// A genuine SQLite ACK for one native incarnation may publish before or after
/// exact rollback to another incarnation with the SAME conversation label. Its
/// committed slots remain settled, but cannot hide the restored shell's earlier
/// unread own mail by advancing its cursor. This tests transport settlement;
/// canonical native application commit qualification remains a separate owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_native_rollback_preserves_unread_custody_across_foreign_ack_progress() {
    for publish_before_rollback in [false, true] {
        let fixture = Fixture::new(true);
        let (root, mut service, sender, target) = native_runtime(&fixture).await;
        let original = service.agent_shell_store().get("%1").unwrap().clone();
        let first = service
            .message_service_mut()
            .prepare_acceptance(
                &sender.agent_id,
                envelope(&sender, &target, "original-shell-unread"),
                MessageScope::Session,
                100,
                4096,
                None,
            )
            .unwrap();
        root.start(service.message_service_mut(), &first, None)
            .unwrap();
        root.observe().await.unwrap();
        root.adopt(service.message_service_mut(), None).unwrap();
        service
            .agent_shell_store_mut()
            .bind_conversation("%1", &original.session_id, 0)
            .unwrap();
        service.refresh_native_message_bindings().unwrap();
        let other = service.agent_shell_store().get("%1").unwrap().clone();
        let second = service
            .message_service_mut()
            .prepare_acceptance(
                &sender.agent_id,
                envelope(&sender, &target, "other-shell-committed"),
                MessageScope::Session,
                101,
                4096,
                None,
            )
            .unwrap();
        root.start(service.message_service_mut(), &second, None)
            .unwrap();
        root.observe().await.unwrap();
        root.adopt(service.message_service_mut(), None).unwrap();
        let selected = service
            .message_service()
            .receive_subscribed(&target.agent_id, 102, 8)
            .unwrap();
        assert_eq!(selected.messages.len(), 1);
        assert_eq!(selected.messages[0].sequence, 2);
        drop(selected);
        let ticket = service
            .message_service_mut()
            .prepare_acknowledgement(&target.agent_id, 2, 512 * 1024)
            .unwrap()
            .unwrap();
        root.start_acknowledgement(service.message_service_mut(), &ticket)
            .unwrap();
        assert_eq!(
            root.observe().await.unwrap(),
            CustodyWorkerStatus::AcknowledgementAwaitingAdoption
        );
        let disk = fixture.disk();
        if publish_before_rollback {
            root.adopt_acknowledgement(service.message_service_mut())
                .unwrap();
        }
        service
            .agent_shell_store_mut()
            .restore_session("%1", original)
            .unwrap();
        service.refresh_native_message_bindings().unwrap();
        if !publish_before_rollback {
            root.adopt_acknowledgement(service.message_service_mut())
                .unwrap();
        }
        let selected = service
            .message_service()
            .receive_subscribed(&target.agent_id, 103, 8)
            .unwrap();
        assert_eq!(
            selected.messages.len(),
            1,
            "publish-before={publish_before_rollback}"
        );
        assert_eq!(selected.messages[0].sequence, 1);
        drop(selected);
        service
            .agent_shell_store_mut()
            .restore_session("%1", other)
            .unwrap();
        service.refresh_native_message_bindings().unwrap();
        assert!(
            service
                .message_service()
                .receive_subscribed(&target.agent_id, 104, 8)
                .unwrap()
                .messages
                .is_empty()
        );
        assert_eq!(fixture.disk(), disk);
    }
}
