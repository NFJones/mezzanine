//! Real timer-service and supervisor acceptance for receive bookkeeping fences.
//!
//! A claimed chronology candidate remains owned while ordinary mail enters the
//! serialized actor. The production timer service must not fail supervision,
//! and its existing settlement wake must later admit the same envelope once.

use super::super::*;
use crate::host::async_runtime::{AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope};
use mez_agent::messaging::{Envelope, MessageScope, Recipient};

/// The actual timer worker submits a peer-delivery event while one idle pane
/// retains a genuine claimed interruption candidate. Its unrelated recipient,
/// control ingress, actor and live PTYs remain usable under the real service
/// supervisor. Checked completion admits the retained deferred recipient through
/// the existing timer, without another envelope or action/provider replay.
#[tokio::test]
async fn async_peer_bookkeeping_deferral_preserves_timer_supervisor_and_panes() {
    qualify_peer_delivery_deferral(None).await;
}

/// A selected overlay can fail before the recipient has any history to read.
/// Discovery, decoding and runtime policy validation must preserve delivery.
#[tokio::test]
async fn async_peer_overlay_refusal_preserves_timer_supervisor_and_mail() {
    for malformed in [b"[history\n".as_slice(), b"\xff".as_slice()] {
        qualify_peer_delivery_deferral(Some(OverlayFault::Contents(malformed))).await;
    }
    qualify_peer_delivery_deferral(Some(OverlayFault::Ambiguous)).await;
    qualify_peer_delivery_deferral(Some(OverlayFault::InvalidAudit)).await;
    qualify_peer_delivery_deferral(Some(OverlayFault::UndefinedPersonality)).await;
    qualify_peer_delivery_deferral(Some(OverlayFault::EmptyHookCommand)).await;
    qualify_peer_delivery_deferral(Some(OverlayFault::ConflictingMcpTransport)).await;
    qualify_peer_delivery_deferral(Some(OverlayFault::MissingMcpCommand)).await;
    qualify_peer_delivery_deferral(Some(OverlayFault::ZeroMcpTimeout)).await;
}

/// Unlike invalid UTF-8, this file contains valid configuration and fails at
/// the OS read boundary after metadata has selected it.
#[tokio::test]
async fn async_peer_overlay_permission_denial_preserves_original_mail() {
    qualify_peer_delivery_deferral(Some(OverlayFault::Unreadable)).await;
}

/// Closing the recipient through authenticated control retires its deferred
/// delivery even when the same supervised timer subsequently sees a repair.
#[tokio::test]
async fn async_peer_overlay_repair_does_not_revive_closed_recipient() {
    qualify_peer_delivery_lifecycle(Some(OverlayFault::Contents(b"[history\n")), true).await;
}

/// Repair may tighten the admission budget; the old policy cannot authorize
/// a turn or consume the original envelope after the new overlay is applied.
#[test]
fn peer_overlay_repair_rechecks_current_loop_limit() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-limit-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    std::fs::write(&overlay, "[agents\n").unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.0.clone(), TrustDecision::Trusted, None)
        .unwrap();
    let mut service = test_service();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_peer_message_loop_limit(2);
    service.set_agent_peer_message_turn_count("agent-%1", 1);
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer(&mut service, "%1", now);
    assert_eq!(
        service.deliver_pending_runtime_agent_messages(now).unwrap(),
        0
    );

    std::fs::write(
        &overlay,
        format!(
            "version = {}\n[agents]\npeer_message_loop_limit = 1\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION,
        ),
    )
    .unwrap();
    let retry = now + 1_000;
    assert_eq!(
        service
            .deliver_pending_runtime_agent_messages(retry)
            .unwrap(),
        0
    );
    assert_eq!(service.agent_peer_message_loop_limit(), 1);
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 1);
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    let recipient = AgentId::opaque("agent-%1").unwrap();
    let messages = service.message_service_mut();
    assert_eq!(messages.subscription(&recipient).unwrap().last_sequence, 0);
    let unread = messages.receive_subscribed(&recipient, retry, 1).unwrap();
    assert_eq!(unread.messages.len(), 1);
    assert_eq!(unread.messages[0].sequence, original.sequence);
    assert_eq!(unread.messages[0].envelope.id, original.message_id);
}

/// Repair must not admit an idle recipient until the primary resumes that
/// exact owner. In contrast to a parked wait, there is no turn to inhibit.
#[test]
fn peer_overlay_repair_waits_for_idle_recipient_resume() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-pause-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    std::fs::write(&overlay, "[agents\n").unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.0.clone(), TrustDecision::Trusted, None)
        .unwrap();
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process(Some("exec cat"))
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer(&mut service, "%1", now);
    assert!(original.accepted);
    assert!(
        !service
            .apply_peer_message_delivery_timer(now, 1)
            .unwrap()
            .applied
    );
    let target = service
        .capture_agent_lifecycle_target(&primary, "%1")
        .unwrap();
    assert!(target.turn_id.is_none());
    let generation = service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));

    std::fs::write(
        &overlay,
        format!(
            "version = {}\n[agents]\nnative_shell_timeout_ms = 37003\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION,
        ),
    )
    .unwrap();
    let retry = now + 1_000;
    assert!(
        !service
            .apply_peer_message_delivery_timer(retry, 2)
            .unwrap()
            .applied
    );
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 0);
    let recipient = AgentId::opaque("agent-%1").unwrap();
    let messages = service.message_service_mut();
    assert_eq!(messages.subscription(&recipient).unwrap().last_sequence, 0);
    let unread = messages.receive_subscribed(&recipient, retry, 1).unwrap();
    assert_eq!(unread.messages.len(), 1);
    assert_eq!(unread.messages[0].sequence, original.sequence);
    assert_eq!(unread.messages[0].envelope.id, original.message_id);

    assert!(
        service
            .resume_agent_lifecycle_target(&primary, &target, generation)
            .unwrap()
    );
    assert!(
        service
            .apply_peer_message_delivery_timer(now + 2_000, 3)
            .unwrap()
            .applied
    );
    let [turn] = service.agent_turn_ledger().turns() else {
        panic!("expected exactly one turn after Resume");
    };
    assert_eq!(turn.conversation_id, target.conversation_id);
    assert_eq!(
        service.agent_native_shell_timeout_ms_for_turn(&turn.turn_id),
        37003
    );
    let label = format!(
        "peer message sequence {} id {}",
        original.sequence, original.message_id
    );
    assert_eq!(
        service.agent_turn_contexts()[&turn.turn_id]
            .blocks()
            .iter()
            .filter(|block| block.label == label
                && block.content.contains("retained ordinary peer evidence"))
            .count(),
        1
    );
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 1);
    assert_eq!(
        service
            .message_service_mut()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        original.sequence
    );
    assert!(
        !service
            .apply_peer_message_delivery_timer(now + 3_000, 4)
            .unwrap()
            .applied
    );
    service.terminate_all_pane_processes().unwrap();
}

/// The old retry must not admit mail to a new conversation at the same pane.
#[test]
fn peer_overlay_repair_does_not_admit_into_new_conversation() {
    qualify_peer_overlay_conversation_replacement(None, false);
}

/// Saved-session adoption replaces the owner just as a fresh reset does.
#[test]
fn peer_overlay_repair_does_not_admit_into_resumed_conversation() {
    qualify_peer_overlay_conversation_replacement(Some(false), false);
}

/// A refused rollover must not supersede an earlier queued source checkpoint.
#[test]
fn peer_overlay_resumed_conversation_adapter_publishes_only_on_success() {
    qualify_peer_overlay_conversation_replacement(Some(true), false);
}

#[test]
fn peer_overlay_direct_resume_publishes_fallback_before_directory_warning() {
    for adapter in [false, true] {
        qualify_peer_overlay_conversation_replacement(Some(adapter), true);
    }
}

fn apply_resume_fixture_checkpoint(
    service: &mut RuntimeSessionService,
    session: &str,
    expected_generation: u64,
    conversation: &str,
) -> Vec<crate::storage::transcript::AgentPresentationEntry> {
    let mut presentation = Vec::new();
    let mut checkpoints = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistAgentSessionMetadata {
                store,
                mezzanine_session_id,
                generation,
                records,
                ..
            } => Some((store, mezzanine_session_id, generation, records)),
            RuntimeSideEffect::PersistPresentationEntries { entries, .. } => {
                presentation.extend(entries);
                None
            }
            _ => None,
        });
    let (store, session_id, generation, records) =
        checkpoints.next().expect("missing fixture checkpoint");
    assert!(checkpoints.next().is_none(), "duplicate fixture checkpoint");
    assert_eq!(session_id, session);
    assert_eq!(generation, expected_generation);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].conversation_id, conversation);
    store
        .save_agent_session_metadata_checkpoint(&session_id, &records)
        .unwrap();
    drop(checkpoints);
    presentation
}

fn qualify_peer_overlay_conversation_replacement(
    resume_with_adapter: Option<bool>,
    unavailable_directory: bool,
) {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-replaced-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    std::fs::write(&overlay, "[agents\n").unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.0.clone(), TrustDecision::Trusted, None)
        .unwrap();
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", root.0.clone());
    let previous = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service.set_agent_peer_message_turn_count("agent-%1", 1);
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer(&mut service, "%1", now);
    assert!(original.accepted);
    assert!(
        !service
            .apply_peer_message_delivery_timer(now, 1)
            .unwrap()
            .applied
    );

    // The overlay is valid again, but the old conversation still has not
    // received its mail. Refresh is not a canonical commit.
    std::fs::write(
        &overlay,
        format!(
            "version = {}\n[agents]\npeer_message_loop_limit = 1\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    assert!(
        !service
            .apply_peer_message_delivery_timer(now + 1_000, 2)
            .unwrap()
            .applied
    );
    assert_eq!(service.agent_peer_message_loop_limit(), 1);
    // Enrich discovery metadata without retiring the resident delivery interval.
    let enriched = service
        .ensure_runtime_message_identity("agent-%1", None, "agent", &["agent-harness"], now + 1_000)
        .unwrap();
    assert_eq!(enriched.capabilities, ["agent-harness"]);
    if let Some(adapter) = resume_with_adapter {
        let store = AgentTranscriptStore::new(root.0.join("transcripts"));
        store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: "peer-resume-target".into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: "target-turn".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "saved target".into(),
            })
            .unwrap();
        if unavailable_directory {
            store
                .append(&mez_agent::transcript::TranscriptEntry {
                    conversation_id: "peer-resume-target".into(),
                    sequence: 2,
                    created_at_unix_seconds: 1,
                    role: mez_agent::transcript::TranscriptRole::System,
                    turn_id: "target-turn".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: format!("cwd={}", root.0.join("missing-directory").display()),
                })
                .unwrap();
        }
        assert!(
            store
                .save_user_objective("peer-resume-target", Some("Resume the saved objective"))
                .unwrap()
        );
        service.set_agent_transcript_store(store.clone());
        service.checkpoint_agent_session_metadata().unwrap();
        let session = service.session().id.to_string();
        let checkpoint = store.load_agent_session_metadata(&session).unwrap();
        if adapter {
            service.use_transcript_effect_adapter();
            service.checkpoint_agent_session_metadata().unwrap();
        }
        let recipient = AgentId::opaque("agent-%1").unwrap();
        let cursor = service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .clone();
        service.fail_next_resident_peer_inbox_rollover_for_tests();
        let error = service
            .execute_agent_shell_resume_command("%1", "/resume peer-resume-target")
            .unwrap_err();
        assert!(
            error.message().contains("resident inbox rollover refusal"),
            "{error}"
        );
        assert_eq!(
            service.agent_shell_store().get("%1").unwrap().session_id,
            previous
        );
        assert_eq!(
            service.message_service().subscription(&recipient),
            Some(&cursor)
        );
        assert!(
            store
                .inspect_presentation("peer-resume-target")
                .unwrap()
                .is_empty(),
            "refused resume published target presentation"
        );
        if adapter {
            let rows = apply_resume_fixture_checkpoint(&mut service, &session, 1, &previous);
            assert!(
                rows.iter()
                    .all(|row| row.conversation_id != "peer-resume-target")
            );
        }
        assert!(
            store.load_agent_session_metadata(&session).unwrap() == checkpoint,
            "refused resume changed the source checkpoint"
        );
        let unread = service
            .message_service()
            .receive_subscribed(&recipient, now + 1_000, 2)
            .unwrap();
        assert_eq!(unread.messages.len(), 1);
        assert_eq!(unread.messages[0].sequence, original.sequence);
        assert_eq!(unread.messages[0].envelope.id, original.message_id);
        if unavailable_directory {
            service
                .execute_agent_shell_resume_command("%1", "/resume peer-resume-target")
                .unwrap();
        } else {
            let outcome = service
                .execute_agent_shell_command(&primary, "/resume peer-resume-target")
                .unwrap();
            let outcome = service
                .run_pending_deferred_agent_command_for_tests()
                .unwrap()
                .unwrap_or(outcome);
            assert!(outcome.contains("resumed=true"), "{outcome}");
        }
        let rows = if adapter {
            assert!(store.load_agent_session_metadata(&session).unwrap() == checkpoint);
            apply_resume_fixture_checkpoint(&mut service, &session, 2, "peer-resume-target")
        } else {
            store.inspect_presentation("peer-resume-target").unwrap()
        };
        if unavailable_directory {
            let rows: Vec<_> = rows
                .iter()
                .filter(|row| row.conversation_id == "peer-resume-target")
                .collect();
            assert_eq!(rows.len(), if adapter { 1 } else { 2 });
            assert_eq!(
                rows[0].source_content_type.as_deref(),
                Some(crate::storage::transcript::fallback::CONTENT_TYPE)
            );
            assert!(rows[0].display_lines.join("").contains("saved target"));
            if !adapter {
                assert!(
                    rows[1]
                        .display_lines
                        .join("")
                        .contains("resume directory unavailable")
                );
            }
            let visible = service
                .agent_pane_screen("%1")
                .unwrap()
                .normal_content_lines()
                .join("\n");
            assert!(
                visible.find("saved target").unwrap()
                    < visible.find("resume directory unavailable").unwrap(),
                "{visible}"
            );
        }
        let committed = store.load_agent_session_metadata(&session).unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].conversation_id, "peer-resume-target");
        assert_eq!(
            service
                .message_service()
                .registered_identity(&recipient)
                .unwrap()
                .objective
                .as_deref(),
            Some("Resume the saved objective")
        );
    } else {
        let outcome = service
            .execute_agent_shell_command(&primary, "/new")
            .unwrap();
        assert!(outcome.contains("new=true"), "{outcome}");
    }
    let replacement = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert_ne!(replacement, previous);
    let recipient = AgentId::opaque("agent-%1").unwrap();
    let cursor = service
        .message_service()
        .subscription(&recipient)
        .unwrap()
        .last_sequence;
    std::fs::write(
        &overlay,
        format!(
            "version = {}\n[agents]\npeer_message_loop_limit = 2\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    let spent = service.agent_peer_message_turn_count("agent-%1");
    service
        .apply_peer_message_delivery_timer(now + 2_000, 3)
        .unwrap();
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), spent);
    assert_eq!(
        service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        cursor
    );
    let sender = AgentId::opaque("agent-service-sender").unwrap();
    let outcomes = service
        .message_service()
        .delivery_outcomes_for(&sender, 2)
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].sequence, original.sequence);
    assert_eq!(outcomes[0].message_id, original.message_id);
    assert_eq!(
        outcomes[0].reason,
        mez_agent::messaging::DeliveryTerminalReason::RecipientRetired
    );

    let fresh = accept_service_peer(&mut service, "%1", now + 3_000);
    assert!(fresh.accepted && fresh.sequence > original.sequence);
    assert_ne!(fresh.message_id, original.message_id);
    service
        .apply_peer_message_delivery_timer(now + 3_000, 4)
        .unwrap();
    let [turn] = service.agent_turn_ledger().turns() else {
        panic!("expected one replacement turn for fresh mail only");
    };
    assert_eq!(turn.conversation_id, replacement);
    let context = &service.agent_turn_contexts()[&turn.turn_id];
    let old_label = format!(
        "peer message sequence {} id {}",
        original.sequence, original.message_id
    );
    let fresh_label = format!(
        "peer message sequence {} id {}",
        fresh.sequence, fresh.message_id
    );
    assert!(
        !context
            .blocks()
            .iter()
            .any(|block| block.label == old_label)
    );
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| block.label == fresh_label)
            .count(),
        1
    );
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);
    assert_eq!(
        service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        fresh.sequence
    );
}

/// A stale refusal must not rotate the current registration or retire fresh
/// mail. Exercise both an expired source and a new registration of the same
/// pane label while the original shell binding still exists.
#[test]
fn peer_overlay_stale_refusal_leaves_fresh_mail_owned() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    for replace_registration in [false, true] {
        let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
            "mez-peer-overlay-stale-{:032x}",
            rand::random::<u128>()
        )));
        std::fs::create_dir_all(root.0.join(".git")).unwrap();
        std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
        let overlay = root.0.join(".mezzanine/config.toml");
        std::fs::write(&overlay, "[agents\n").unwrap();
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(root.0.clone(), TrustDecision::Trusted, None)
            .unwrap();
        let mut service = test_service();
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
            .unwrap();
        service.set_project_trust_store(trust, None);
        service.set_pane_current_working_directory("%1", root.0.clone());
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let now = crate::runtime::current_unix_millis().saturating_sub(2_000);
        let first = accept_service_peer_with_ttl(
            &mut service,
            "%1",
            now,
            (!replace_registration).then_some(500),
        );
        assert!(first.accepted);
        assert!(
            !service
                .apply_peer_message_delivery_timer(now, 1)
                .unwrap()
                .applied
        );

        let recipient = AgentId::opaque("agent-%1").unwrap();
        if replace_registration {
            assert!(
                service
                    .retire_runtime_message_identity_after_native_commits(&recipient)
                    .unwrap()
            );
        } else {
            // Settle the expiry while the refusal still belongs to the shell.
            assert!(
                service
                    .apply_peer_message_delivery_timer(now + 1_000, 2)
                    .unwrap()
                    .applied
            );
        }
        let fresh = accept_service_peer(&mut service, "%1", now + 1_500);
        assert!(fresh.accepted && fresh.sequence > first.sequence);
        let cursor = service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .last_sequence;
        let old_cid = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        let outcome = service
            .execute_agent_shell_command(&primary, "/new")
            .unwrap();
        assert!(outcome.contains("new=true"), "{outcome}");
        assert_ne!(
            service.agent_shell_store().get("%1").unwrap().session_id,
            old_cid
        );
        assert_eq!(
            service
                .message_service()
                .subscription(&recipient)
                .unwrap()
                .last_sequence,
            cursor
        );
        let unread = service
            .message_service()
            .receive_subscribed(&recipient, now + 2_000, 2)
            .unwrap();
        assert_eq!(unread.messages.len(), 1);
        assert_eq!(unread.messages[0].sequence, fresh.sequence);
        assert_eq!(unread.messages[0].envelope.id, fresh.message_id);
        assert!(service.agent_turn_ledger().turns().is_empty());
    }
}

/// Inbox rotation ends unread delivery, not an already committed application
/// handoff. Hold the latter at the existing post-cursor fault boundary.
#[test]
fn peer_overlay_rollover_preserves_committed_resident_handoff() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-handoff-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.0.clone(), TrustDecision::Trusted, None)
        .unwrap();
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let recipient = AgentId::opaque("agent-%1").unwrap();
    let now = crate::runtime::current_unix_millis();
    let committed = accept_service_peer(&mut service, "%1", now);
    assert!(committed.accepted);
    service.fail_next_peer_message_receive_after_cursor_advance_for_tests();
    let error = service
        .apply_peer_message_delivery_timer(now, 1)
        .unwrap_err();
    assert!(
        error.to_string().contains("after cursor advancement"),
        "{error}"
    );
    let [turn] = service.agent_turn_ledger().turns() else {
        panic!("expected the original partial receive turn");
    };
    let turn = turn.clone();
    assert_eq!(
        service.resident_peer_handoff_for_tests(&recipient, committed.sequence),
        Some(None)
    );
    assert_eq!(
        service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        committed.sequence
    );
    service
        .finish_agent_turn_without_shell_session(&turn, mez_agent::AgentTurnState::Interrupted)
        .unwrap();

    std::fs::write(&overlay, "[agents\n").unwrap();
    let deferred = accept_service_peer(&mut service, "%1", now + 1);
    assert!(deferred.accepted);
    // Refuse the new envelope before letting the existing handoff settle.
    service.defer_next_memory_peer_handoff_settlement_for_tests();
    assert!(
        !service
            .apply_peer_message_delivery_timer(now + 1, 2)
            .unwrap()
            .applied
    );
    assert_eq!(
        service.resident_peer_handoff_for_tests(&recipient, committed.sequence),
        Some(None)
    );

    let outcome = service
        .execute_agent_shell_command(&primary, "/new")
        .unwrap();
    assert!(outcome.contains("new=true"), "{outcome}");
    assert_ne!(
        service.agent_shell_store().get("%1").unwrap().session_id,
        turn.conversation_id
    );
    assert_eq!(
        service.resident_peer_handoff_for_tests(&recipient, committed.sequence),
        Some(Some(true))
    );
    service
        .apply_peer_message_delivery_timer(now + 1_001, 3)
        .unwrap();
    assert_eq!(
        service.resident_peer_handoff_for_tests(&recipient, committed.sequence),
        None
    );
    assert_eq!(service.agent_turn_ledger().turns().len(), 1);
    assert!(service.pending_agent_provider_tasks().is_empty());
    let sender = AgentId::opaque("agent-service-sender").unwrap();
    let outcomes = service
        .message_service()
        .delivery_outcomes_for(&sender, 2)
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].sequence, deferred.sequence);
    assert_eq!(
        outcomes[0].reason,
        mez_agent::messaging::DeliveryTerminalReason::RecipientRetired
    );
}

/// Repair alone must not reactivate a revoked overlay. The shared loop budget
/// holds the original mail until the persisted trust decision changes again.
#[test]
fn peer_overlay_repair_uses_persisted_revocation_and_regrant() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-trust-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    let database = root.0.join("trust.sqlite");
    let valid = format!(
        "version = {}\n[agents]\npeer_message_loop_limit = 2\n",
        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
    );
    std::fs::write(&overlay, &valid).unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide_at(root.0.clone(), TrustDecision::Trusted, None, 1)
        .unwrap();
    trust.save_to_file(&database).unwrap();
    let mut service = test_service();
    service.set_project_trust_store(trust.clone(), Some(database.clone()));
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\npeer_message_loop_limit = 1\n".into(),
        }])
        .unwrap();
    service
        .refresh_project_config_layers_for_pane("%1")
        .unwrap();
    assert_eq!(service.agent_peer_message_loop_limit(), 2);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_peer_message_turn_count("agent-%1", 1);

    std::fs::write(&overlay, "[agents\n").unwrap();
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer(&mut service, "%1", now);
    assert!(
        !service
            .apply_peer_message_delivery_timer(now, 1)
            .unwrap()
            .applied
    );

    trust
        .decide_at(root.0.clone(), TrustDecision::Revoked, None, 2)
        .unwrap();
    trust.save_to_file(&database).unwrap();
    std::fs::write(&overlay, &valid).unwrap();
    let revoked = now + 1_000;
    assert!(
        !service
            .apply_peer_message_delivery_timer(revoked, 1)
            .unwrap()
            .applied
    );
    assert_eq!(service.agent_peer_message_loop_limit(), 1);
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 1);
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    let recipient = AgentId::opaque("agent-%1").unwrap();
    assert_eq!(
        service
            .message_service_mut()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        0
    );

    trust
        .decide_at(root.0.clone(), TrustDecision::Trusted, None, 3)
        .unwrap();
    trust.save_to_file(&database).unwrap();
    let regranted = now + 2_000;
    assert!(
        service
            .apply_peer_message_delivery_timer(regranted, 1)
            .unwrap()
            .applied
    );
    assert_eq!(service.agent_peer_message_loop_limit(), 2);
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 2);
    let tasks = service.pending_agent_provider_tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].agent_id, "agent-%1");
    let label = format!(
        "peer message sequence {} id {}",
        original.sequence, original.message_id
    );
    assert_eq!(
        service.agent_turn_contexts()[&tasks[0].turn_id]
            .blocks()
            .iter()
            .filter(|block| block.label == label)
            .count(),
        1
    );
    assert_eq!(
        service
            .message_service_mut()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        original.sequence
    );
    assert!(
        !service
            .apply_peer_message_delivery_timer(regranted + 1_000, 1)
            .unwrap()
            .applied
    );
}

/// A refused recipient remains subject to expiry, not a synthetic ACK.
#[test]
fn peer_overlay_refusal_preserves_expiry_and_reports_once() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-expiry-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    std::fs::write(&overlay, "[agents\n").unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.0.clone(), TrustDecision::Trusted, None)
        .unwrap();
    let mut service = test_service();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer_with_ttl(&mut service, "%1", now, Some(2_500));
    for offset in [0, 1, 1_000, 2_000] {
        let transition = service
            .apply_peer_message_delivery_timer(now + offset, 1)
            .unwrap();
        assert!(!transition.applied);
        assert_eq!(transition.side_effects.len(), 1);
    }
    let pane = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join(" ");
    assert_eq!(
        pane.matches("project overlay unavailable").count(),
        1,
        "{pane}"
    );
    let expiry = now + 2_501;
    service
        .apply_peer_message_delivery_timer(expiry, 1)
        .unwrap();
    std::fs::write(
        &overlay,
        format!(
            "version = {}\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    service
        .apply_peer_message_delivery_timer(expiry + 1_000, 1)
        .unwrap();
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 0);
    let recipient = AgentId::opaque("agent-%1").unwrap();
    let sender = AgentId::opaque("agent-service-sender").unwrap();
    let messages = service.message_service_mut();
    assert_eq!(messages.subscription(&recipient).unwrap().last_sequence, 0);
    assert!(
        messages
            .receive_subscribed(&recipient, expiry, 1)
            .unwrap()
            .messages
            .is_empty()
    );
    let outcomes = messages.delivery_outcomes_for(&sender, 2).unwrap();
    assert_eq!(
        outcomes.len(),
        1,
        "original sender must retain one terminal outcome"
    );
    assert!(original.accepted);
    let outcome = &outcomes[0];
    assert_eq!(outcome.sequence, original.sequence);
    assert_eq!(outcome.message_id, original.message_id);
    assert_eq!(outcome.recipient.recipient, recipient.as_str());
    assert_eq!(
        outcome.reason,
        mez_agent::messaging::DeliveryTerminalReason::Expired
    );
    assert_eq!(outcome.observed_at_ms, expiry);
}

/// The retry marker cannot revive mail after its exact recipient retires.
#[test]
fn peer_overlay_repair_does_not_revive_retired_delivery() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-overlay-retired-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let overlay = root.0.join(".mezzanine/config.toml");
    std::fs::write(&overlay, "[agents\n").unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.0.clone(), TrustDecision::Trusted, None)
        .unwrap();
    let mut service = test_service();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer(&mut service, "%1", now);
    let recipient = AgentId::opaque("agent-%1").unwrap();
    assert!(original.accepted);
    assert!(
        !service
            .apply_peer_message_delivery_timer(now, 1)
            .unwrap()
            .applied
    );
    assert_eq!(
        service
            .message_service_mut()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        0
    );

    assert!(
        service
            .retire_runtime_message_identity_after_native_commits(&recipient)
            .unwrap()
    );
    service.agent_shell_store_mut().remove_session("%1");
    std::fs::write(
        &overlay,
        format!(
            "version = {}\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    for offset in [1_000, 2_000] {
        service
            .apply_peer_message_delivery_timer(now + offset, 1)
            .unwrap();
    }

    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(service.agent_peer_message_turn_count("agent-%1"), 0);
    let sender = AgentId::opaque("agent-service-sender").unwrap();
    let messages = service.message_service_mut();
    assert!(messages.subscription(&recipient).is_none());
    let outcomes = messages.delivery_outcomes_for(&sender, 2).unwrap();
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert_eq!(outcome.sequence, original.sequence);
    assert_eq!(outcome.message_id, original.message_id);
    assert_eq!(outcome.recipient.recipient, recipient.as_str());
    assert_eq!(
        outcome.reason,
        mez_agent::messaging::DeliveryTerminalReason::RecipientRetired
    );
}

struct PeerFixtureRoot(std::path::PathBuf);

impl Drop for PeerFixtureRoot {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!(
                "peer fixture cleanup failed at {}: {error}",
                self.0.display()
            );
        }
    }
}

#[derive(Clone, Copy)]
enum OverlayFault {
    Contents(&'static [u8]),
    Ambiguous,
    InvalidAudit,
    UndefinedPersonality,
    EmptyHookCommand,
    ConflictingMcpTransport,
    MissingMcpCommand,
    ZeroMcpTimeout,
    Unreadable,
}

async fn qualify_peer_delivery_deferral(malformed_overlay: Option<OverlayFault>) {
    qualify_peer_delivery_lifecycle(malformed_overlay, false).await;
}

async fn qualify_peer_delivery_lifecycle(malformed_overlay: Option<OverlayFault>, close: bool) {
    use std::os::unix::fs::PermissionsExt;

    let root = PeerFixtureRoot(std::env::temp_dir().join(format!(
        "mez-peer-bookkeeping-service-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    )));
    std::fs::create_dir(&root.0).unwrap();
    let store = AgentTranscriptStore::new(root.0.join("transcripts"));
    let mut service = test_service();
    let sibling_provider = if matches!(malformed_overlay, Some(OverlayFault::InvalidAudit)) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: format!(
                    "[agents]\n\
                     default_provider = \"local-chat\"\n\
                     default_model_profile = \"default\"\n\
                     session_title_policy = \"first_prompt\"\n\
                     [providers.local-chat]\n\
                     kind = \"openai-compatible\"\n\
                     base_url = \"http://{address}/v1\"\n\
                     models = [\"local-chat-model\"]\n\
                     default_model = \"local-chat-model\"\n\
                     [providers.local-chat.options]\n\
                     maap_output = \"structured_json\"\n\
                     structured_output = \"json_schema\"\n\
                     [model_profiles.default]\n\
                     provider = \"local-chat\"\n\
                     model = \"local-chat-model\"\n"
                ),
            }])
            .unwrap();
        service.set_auth_store(crate::security::auth::AuthStore::new(
            crate::security::auth::AuthPaths::under_config_root(&root.0.join("auth")),
        ));
        Some(listener)
    } else {
        None
    };
    service.set_agent_transcript_store(store);
    service.use_transcript_effect_adapter();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 1)
        .unwrap();
    let command = "/bin/sh -c 'stty -echo && printf \"peer-ready\\n\" && exec cat'";
    service.start_initial_pane_process(Some(command)).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let interruption = malformed_overlay.is_none().then(|| {
        service
            .execute_agent_shell_command(&primary, "retain interrupted chronology")
            .unwrap();
        let stopped = service.pending_agent_provider_tasks().pop().unwrap();
        service
            .execute_agent_shell_command(&primary, "/stop")
            .unwrap();
        (
            stopped.turn_id,
            service.claim_bookkeeping_candidates().pop().unwrap(),
        )
    });
    service
        .split_pane_with_process(&primary, SplitDirection::Vertical, Some(command))
        .unwrap();
    if close {
        service
            .split_pane_with_process(&primary, SplitDirection::Vertical, Some(command))
            .unwrap();
    }
    let overlay = malformed_overlay.map(|fault| {
        use crate::security::project::{ProjectTrustStore, TrustDecision};
        let project = root.0.join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(project.join(".mezzanine")).unwrap();
        let overlay = project.join(".mezzanine/config.toml");
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(project.clone(), TrustDecision::Trusted, None)
            .unwrap();
        service.set_project_trust_store(trust, None);
        if close {
            service.set_pane_current_working_directory("%3", project.clone());
        }
        service.set_pane_current_working_directory("%1", project);
        match fault {
            OverlayFault::Contents(bytes) => std::fs::write(&overlay, bytes).unwrap(),
            OverlayFault::InvalidAudit => std::fs::write(
                &overlay,
                format!(
                    "version = {}\n[audit]\nenabled = true\nformat = \"unsupported\"\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap(),
            OverlayFault::UndefinedPersonality => std::fs::write(
                &overlay,
                format!(
                    "version = {}\n[agents]\ndefault_personality = \"missing\"\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap(),
            OverlayFault::EmptyHookCommand => std::fs::write(
                &overlay,
                format!(
                    "version = {}\n[hooks.empty]\nevent = \"user_prompt_submit\"\ncommand = \"\"\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap(),
            OverlayFault::ConflictingMcpTransport => std::fs::write(
                &overlay,
                format!(
                    "version = {}\n[mcp_servers.fixture]\nurl = \"http://127.0.0.1:1/mcp\"\nargs = [\"fixture\"]\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap(),
            OverlayFault::MissingMcpCommand => std::fs::write(
                &overlay,
                format!(
                    "version = {}\n[mcp_servers.fixture]\nenabled = false\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap(),
            OverlayFault::ZeroMcpTimeout => std::fs::write(
                &overlay,
                format!(
                    "version = {}\n[mcp_servers.fixture]\nenabled = false\ncommand = \"/bin/true\"\nstartup_timeout_ms = 0\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap(),
            OverlayFault::Unreadable => {
                std::fs::write(
                    &overlay,
                    format!(
                        "version = {}\n",
                        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&overlay, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            OverlayFault::Ambiguous => {
                std::fs::write(
                    &overlay,
                    format!(
                        "version = {}\n",
                        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                    ),
                )
                .unwrap();
                std::fs::write(
                    overlay.with_extension("yaml"),
                    format!(
                        "version: {}\n",
                        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                    ),
                )
                .unwrap();
            }
        }
        overlay
    });
    if matches!(malformed_overlay, Some(OverlayFault::Unreadable)) {
        let path = overlay.as_ref().unwrap();
        assert!(std::fs::metadata(path).unwrap().is_file());
        match std::fs::read_to_string(path) {
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
            // Privileged runners can read mode-000 files; do not describe
            // a successful read as exercising the refusal path.
            Ok(_) => {
                eprintln!("skipping mode-000 overlay refusal: runner can read the file");
                service.terminate_all_pane_processes().unwrap();
                return;
            }
        }
    }
    let now = crate::runtime::current_unix_millis();
    let original = accept_service_peer(&mut service, "%1", now);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%2")
        .unwrap();
    accept_service_peer(&mut service, "%2", now);
    let repair_witness = close.then(|| {
        service
            .agent_shell_store_mut()
            .enter_or_resume("%3")
            .unwrap();
        let delivery = accept_service_peer(&mut service, "%3", now);
        assert!(delivery.accepted);
        delivery
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let actor_task = tokio::spawn(actor.run());
    // Clear unrelated initial timer effects; install one exact actor-owned
    // delivery timer with a short test delay, never a changed product cadence.
    handle.drain_timer_side_effects(64).await.unwrap();
    handle
        .queue_runtime_side_effects(vec![RuntimeSideEffect::ScheduleTimer {
            key: RuntimeTimerKey::new(
                RuntimeTimerKind::PeerMessageDelivery,
                "peer-message-delivery",
                100,
            ),
            delay_ms: 1,
        }])
        .await
        .unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let timer_handle = handle.clone();
    let shutdown_handle = handle.clone();
    let persistence = sibling_provider.as_ref().map(|_| {
        crate::host::async_runtime::build_async_persistence_side_effect_service(
            "peer-sibling-persistence",
            handle.clone(),
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: u64::MAX,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
        )
        .unwrap()
    });
    let supervision = tokio::spawn(async move {
        let result = supervise_async_runtime_services(
            vec![
                AsyncRuntimeService::new_auxiliary("peer-delivery-timers", async move {
                    let config = AsyncRuntimeSideEffectServiceConfig {
                        max_polls: u64::MAX,
                        drain_limit: 64,
                        idle_interval: Duration::from_millis(1),
                    };
                    let report = run_async_runtime_timer_side_effect_service(
                        &timer_handle,
                        config,
                        now,
                        |_, _| false,
                    )
                    .await?;
                    Ok(AsyncRuntimeServiceExit::completed(report.fired))
                }),
                AsyncRuntimeService::new("live-session-lifetime", async move {
                    let _ = stop_rx.await;
                    Ok(AsyncRuntimeServiceExit::completed(0))
                }),
            ]
            .into_iter()
            .chain(persistence)
            .collect(),
            std::future::pending(),
        )
        .await;
        // This is the SessionRuntime coupling: any service-fatal error shuts
        // down the actor, so subsequent control/PTY proofs cannot pass on a
        // cached supervisor status after a timer service failure.
        let _ = shutdown_handle.shutdown().await;
        result
    });
    wait_for_peer_task(&handle, "agent-%2").await;
    assert_eq!(
        handle.lifecycle_state().await.unwrap(),
        RuntimeLifecycleState::Running
    );
    assert!(!supervision.is_finished());
    let tasks = handle.pending_agent_provider_tasks().await.unwrap();
    assert_eq!(
        tasks
            .iter()
            .filter(|task| task.agent_id == "agent-%1")
            .count(),
        0
    );
    assert_eq!(
        tasks
            .iter()
            .filter(|task| task.agent_id == "agent-%2")
            .count(),
        1
    );
    let initialized = handle.handle_control_input_for_connection(
        crate::control::encode_control_body(r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"requested_role":"primary","requested_version":2,"client_name":"bookkeeping-survivor","client":{"name":"bookkeeping-survivor","interactive":true,"terminal":{"columns":100,"rows":30,"term":"xterm"}}}}"#),
        1024 * 1024, ControlConnectionState::new(true, true),
    ).await.unwrap();
    let shown = handle.handle_control_input_for_connection(
        crate::control::encode_control_body(r#"{"jsonrpc":"2.0","id":"show","method":"agent/shell/show","params":{"target":{"pane_id":"%2"},"idempotency_key":"bookkeeping-live-show"}}"#),
        1024 * 1024, initialized.connection,
    ).await.unwrap();
    let (body, _) = crate::control::decode_control_frame(&shown.output, 1024 * 1024).unwrap();
    assert!(body.contains(r#""visible":true"#), "{body}");
    if let Some(repair_witness) = repair_witness {
        assert!(tasks.iter().all(|task| task.agent_id != "agent-%3"));
        let sibling_turn = &tasks
            .iter()
            .find(|task| task.agent_id == "agent-%2")
            .unwrap()
            .turn_id;
        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %2".into())
            .await
            .unwrap();
        let stopped = handle.handle_control_input_for_connection(
            crate::control::encode_control_body(r#"{"jsonrpc":"2.0","id":"stop","method":"agent/shell/command","params":{"input":"/stop","idempotency_key":"peer-overlay-stop"}}"#),
            1024 * 1024, ControlConnectionState::trusted_existing_client(primary),
        ).await.unwrap();
        let (body, _) = crate::control::decode_control_frame(&stopped.output, 1024 * 1024).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["result"]["command"], "stop", "{reply}");
        assert_eq!(reply["result"]["pane_id"], "%2", "{reply}");
        assert!(
            reply["result"]["body"]
                .as_str()
                .unwrap()
                .starts_with(&format!("turn_id={sibling_turn} ")),
            "{reply}"
        );
        let result = handle.handle_control_input_for_connection(
            crate::control::encode_control_body(r#"{"jsonrpc":"2.0","id":"close","method":"pane/close","params":{"target":{"pane_id":"%1"},"force":true,"idempotency_key":"peer-overlay-close"}}"#),
            1024 * 1024, shown.connection,
        ).await.unwrap();
        let (body, _) = crate::control::decode_control_frame(&result.output, 1024 * 1024).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["result"]["closed"], true, "{reply}");
        std::fs::write(
            overlay.as_ref().unwrap(),
            format!(
                "version = {}\n",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION
            ),
        )
        .unwrap();
        // The other affected pane stays bound and keeps the timer armed.
        // Its admission witnesses a real post-repair sweep without a new send.
        wait_for_peer_task(&handle, "agent-%3").await;
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .iter()
                .all(|task| task.agent_id == "agent-%3")
        );
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        assert!(!supervision.is_finished());
        stop_tx.send(()).unwrap();
        assert!(!supervision.await.unwrap().unwrap().shutdown_requested);
        let mut exit = actor_task.await.unwrap();
        assert!(!exit.service.session().contains_pane("%1"));
        assert!(exit.service.session().contains_pane("%2"));
        let stopped_turns = exit
            .service
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| turn.agent_id == "agent-%2")
            .collect::<Vec<_>>();
        assert_eq!(stopped_turns.len(), 1);
        assert_eq!(&stopped_turns[0].turn_id, sibling_turn);
        assert_eq!(
            stopped_turns[0].state,
            mez_agent::AgentTurnState::Interrupted
        );
        assert!(
            exit.service
                .agent_turn_ledger()
                .turns()
                .iter()
                .all(|turn| turn.agent_id != "agent-%1")
        );
        let recipient = AgentId::opaque("agent-%1").unwrap();
        let sender = AgentId::opaque("agent-service-sender").unwrap();
        let messages = exit.service.message_service_mut();
        assert!(messages.subscription(&recipient).is_none());
        assert_eq!(
            messages
                .subscription(&AgentId::opaque("agent-%3").unwrap())
                .unwrap()
                .last_sequence,
            repair_witness.sequence
        );
        let outcomes = messages.delivery_outcomes_for(&sender, 2).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].sequence, original.sequence);
        assert_eq!(outcomes[0].message_id, original.message_id);
        assert_eq!(outcomes[0].recipient.recipient, recipient.as_str());
        assert_eq!(
            outcomes[0].reason,
            mez_agent::messaging::DeliveryTerminalReason::RecipientRetired
        );
        exit.service.terminate_all_pane_processes().unwrap();
        return;
    }
    let completed_sibling = if let Some(listener) = sibling_provider {
        let sibling = &tasks
            .iter()
            .find(|task| task.agent_id == "agent-%2")
            .unwrap()
            .turn_id;
        complete_peer_sibling_before_repair(&handle, listener, sibling).await;
        assert!(!supervision.is_finished());
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty()
        );
        Some(sibling.clone())
    } else {
        None
    };
    if overlay.is_none() {
        prove_live_peer_panes(&handle).await;
    }
    let duplicate = if let Some((stopped, work)) = interruption {
        let duplicate = work.clone();
        let history = work.execute();
        handle
            .sender
            .send(AsyncRuntimeRequestEnvelope::new(
                AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history },
            ))
            .await
            .unwrap();
        Some((stopped, duplicate))
    } else {
        let overlay = overlay.as_ref().unwrap();
        if matches!(malformed_overlay, Some(OverlayFault::Unreadable)) {
            std::fs::set_permissions(overlay, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Keep the server disabled and repair its settings rather than removing
        // the server, so rejecting all stdio configurations cannot pass.
        let server = match malformed_overlay {
            Some(OverlayFault::MissingMcpCommand) => {
                "\n[mcp_servers.fixture]\nenabled = false\ncommand = \"/bin/true\"\n"
            }
            Some(OverlayFault::ZeroMcpTimeout) => {
                "\n[mcp_servers.fixture]\nenabled = false\ncommand = \"/bin/true\"\nstartup_timeout_ms = 500\n"
            }
            _ => "",
        };
        std::fs::write(
            overlay,
            format!(
                "version = {}\n[agents]\nnative_shell_timeout_ms = 37003\n{server}",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION,
            ),
        )
        .unwrap();
        if matches!(malformed_overlay, Some(OverlayFault::Ambiguous)) {
            std::fs::remove_file(overlay.with_extension("yaml")).unwrap();
        }
        None
    };
    // The same continuously supervised timer must adopt the retained source
    // after bookkeeping settlement or overlay repair, without another send.
    assert_eq!(
        handle.lifecycle_state().await.unwrap(),
        RuntimeLifecycleState::Running
    );
    wait_for_peer_task(&handle, "agent-%1").await;
    let tasks = handle.pending_agent_provider_tasks().await.unwrap();
    assert_eq!(
        tasks
            .iter()
            .filter(|task| task.agent_id == "agent-%1")
            .count(),
        1
    );
    if let Some((stopped, duplicate)) = duplicate {
        assert!(!tasks.iter().any(|task| task.turn_id == stopped));
        handle
            .sender
            .send(AsyncRuntimeRequestEnvelope::new(
                AsyncRuntimeRequest::CompleteBookkeepingCandidate {
                    work: duplicate,
                    history: Ok((Vec::new(), 1)),
                },
            ))
            .await
            .unwrap();
    }
    assert_eq!(
        handle.lifecycle_state().await.unwrap(),
        RuntimeLifecycleState::Running
    );
    assert!(!supervision.is_finished());
    if overlay.is_some() {
        // PTY transfer changes the actor's cwd observation. Exercise the
        // unchanged original binding through repair before taking the PTYs.
        prove_live_peer_panes(&handle).await;
    }
    stop_tx.send(()).unwrap();
    assert!(!supervision.await.unwrap().unwrap().shutdown_requested);
    let mut exit = actor_task.await.unwrap();
    if let Some(sibling) = completed_sibling {
        let turn = exit.service.agent_turn_ledger().turn(&sibling).unwrap();
        assert_eq!(turn.agent_id, "agent-%2");
        assert_eq!(turn.state, mez_agent::AgentTurnState::Completed);
    }
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| turn.agent_id == "agent-%1")
            .count(),
        if overlay.is_some() { 1 } else { 2 }
    );
    let recipient = AgentId::opaque("agent-%1").unwrap();
    let sequence = exit
        .service
        .message_service_mut()
        .subscription(&recipient)
        .unwrap()
        .last_sequence;
    assert_eq!(sequence, original.sequence);
    if overlay.is_some() {
        let turn = exit
            .service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.agent_id == "agent-%1")
            .unwrap();
        let label = format!(
            "peer message sequence {sequence} id {}",
            original.message_id
        );
        assert_eq!(
            exit.service.agent_turn_contexts()[&turn.turn_id]
                .blocks()
                .iter()
                .filter(|block| block.label == label
                    && block.content.contains("retained ordinary peer evidence"))
                .count(),
            1
        );
        assert_eq!(
            exit.service
                .agent_native_shell_timeout_ms_for_turn(&turn.turn_id),
            37003
        );
    }
    assert_eq!(
        exit.service
            .deliver_pending_runtime_agent_messages(crate::runtime::current_unix_millis())
            .unwrap(),
        0
    );
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Run the real provider driver only until it settles the sibling's exact
/// turn. Repair remains gated on this witness, and no auxiliary model work is
/// configured. All three futures are scoped to the bounded test operation.
async fn complete_peer_sibling_before_repair(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    listener: tokio::net::TcpListener,
    turn: &str,
) {
    let done = AtomicBool::new(false);
    let responded = AtomicBool::new(false);
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = async_provider_concurrency_read_http_request(&mut stream).await;
        assert!(request.contains("retained ordinary peer evidence"));
        async_provider_concurrency_write_chat_response(&mut stream, "healthy peer completed").await;
        responded.store(true, Ordering::SeqCst);
    };
    let observe = async {
        while handle
            .provider_turn_state_and_ownership_for_tests(turn)
            .await
            .unwrap()
            .0
            != Some(mez_agent::AgentTurnState::Completed)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        done.store(true, Ordering::SeqCst);
    };
    let provider = Box::pin(run_async_agent_provider_service(
        handle,
        AsyncAgentProviderServiceConfig::new(1)
            .unwrap()
            .with_idle_interval(Duration::from_millis(5))
            .unwrap(),
        |_, _| done.load(Ordering::SeqCst),
    ));
    let ((), (), report) = tokio::time::timeout(Duration::from_secs(10), async {
        let provider = async { provider.await.expect("sibling provider driver failed") };
        tokio::join!(server, observe, provider)
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "healthy peer must finish before repair (response sent: {}, completion observed: {})",
            responded.load(Ordering::SeqCst),
            done.load(Ordering::SeqCst)
        )
    });
    assert_eq!(report.executions, 1);
}

/// Isolates the additive checked-completion wake from ordinary maintenance by
/// explicitly cancelling the fixture's initial delivery timer. A current exact
/// candidate may rearm it once; an old candidate accepted for its archived
/// conversation after replacement/removal, or any duplicate, must not wake the
/// replacement. No provider task or receive cursor is committed by callbacks.
#[tokio::test]
async fn async_peer_bookkeeping_callback_wakes_only_current_exact_owner() {
    for mode in ["current", "replaced", "removed"] {
        let store = AgentTranscriptStore::new(std::env::temp_dir().join(format!(
            "mez-peer-callback-{mode}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        let mut service = test_service();
        service.set_agent_transcript_store(store);
        service.use_transcript_effect_adapter();
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
            .unwrap();
        service
            .start_initial_pane_process(Some("cat >/dev/null"))
            .unwrap();
        let original = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        service
            .execute_agent_shell_command(&primary, "old exact chronology")
            .unwrap();
        service
            .execute_agent_shell_command(&primary, "/stop")
            .unwrap();
        let work = service.claim_bookkeeping_candidates().pop().unwrap();
        if mode != "current" {
            service.agent_shell_store_mut().remove_session("%1");
            if mode == "replaced" {
                let replacement = service
                    .agent_shell_store_mut()
                    .enter_or_resume("%1")
                    .unwrap()
                    .session_id
                    .clone();
                assert_ne!(replacement, original);
            }
        }
        accept_service_peer(&mut service, "%1", crate::runtime::current_unix_millis());
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let client = async {
            let timer = handle
                .drain_timer_side_effects(64)
                .await
                .unwrap()
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == RuntimeTimerKind::PeerMessageDelivery =>
                    {
                        Some(key)
                    }
                    _ => None,
                })
                .expect("retained fixture mail must own its ordinary startup timer");
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::CancelTimer { key: timer }])
                .await
                .unwrap();
            handle.drain_timer_side_effects(64).await.unwrap();
            let duplicate = work.clone();
            let history = work.execute();
            handle
                .sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history },
                ))
                .await
                .unwrap();
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            let timers = handle.drain_timer_side_effects(64).await.unwrap();
            let wakes = timers.iter().filter(|effect| matches!(effect, RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == RuntimeTimerKind::PeerMessageDelivery)).count();
            assert_eq!(wakes, usize::from(mode == "current"), "{mode}: {timers:?}");
            // Draining effects does not retire actor timer ownership. Cancel
            // the first rearm so a duplicate cannot hide behind timer_active.
            for effect in timers {
                if let RuntimeSideEffect::ScheduleTimer { key, .. } = effect
                    && key.kind == RuntimeTimerKind::PeerMessageDelivery
                {
                    handle
                        .queue_runtime_side_effects(vec![RuntimeSideEffect::CancelTimer { key }])
                        .await
                        .unwrap();
                }
            }
            handle.drain_timer_side_effects(64).await.unwrap();
            handle
                .sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteBookkeepingCandidate {
                        work: duplicate,
                        history: Ok((Vec::new(), 1)),
                    },
                ))
                .await
                .unwrap();
            handle.lifecycle_state().await.unwrap();
            assert!(!handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect, RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == RuntimeTimerKind::PeerMessageDelivery)));
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .is_empty()
            );
            handle.shutdown().await.unwrap();
        };
        let ((), mut exit) = tokio::join!(client, actor.run());
        assert_eq!(exit.service.agent_turn_ledger().turns().len(), 1);
        assert_eq!(
            exit.service
                .message_service_mut()
                .subscription(&AgentId::opaque("agent-%1").unwrap())
                .unwrap()
                .last_sequence,
            0
        );
        exit.service.terminate_all_pane_processes().unwrap();
    }
}

/// Waits on actor-owned side-effect revisions until the specific recipient's
/// task exists. No explicit sweep, timer resubmission, provider execution or
/// fixed sleep can substitute for the production timer's actual admission.
async fn wait_for_peer_task(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    agent: &str,
) {
    let mut watcher = handle.side_effect_delivery_watcher();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let _ = watcher.borrow_and_update();
            if handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .iter()
                .any(|task| task.agent_id == agent)
            {
                return;
            }
            watcher
                .changed()
                .await
                .expect("actor must stay live while awaiting timer delivery");
        }
    })
    .await
    .expect("supervised timer must admit the specific peer recipient");
}

/// Accepts ordinary model-originated mail, not a runtime lifecycle bridge.
fn accept_service_peer(
    service: &mut RuntimeSessionService,
    pane: &str,
    now: u64,
) -> mez_agent::messaging::Delivery {
    accept_service_peer_with_ttl(service, pane, now, None)
}

fn accept_service_peer_with_ttl(
    service: &mut RuntimeSessionService,
    pane: &str,
    now: u64,
    ttl_ms: Option<u64>,
) -> mez_agent::messaging::Delivery {
    let recipient = service
        .ensure_runtime_message_identity(
            &format!("agent-{pane}"),
            mez_core::ids::PaneId::opaque(pane),
            "agent",
            &[],
            now,
        )
        .unwrap();
    service
        .message_service_mut()
        .subscribe_from_retained_start(&recipient.agent_id)
        .unwrap();
    let sender = service
        .ensure_runtime_message_identity("agent-service-sender", None, "agent", &[], now)
        .unwrap();
    service
        .message_service_mut()
        .accept_at_with_scope(
            &sender.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: format!("service-receive-{pane}-{now}"),
                message_type: "send".into(),
                time: format!("runtime:{now}"),
                sender: sender.clone(),
                recipient: Recipient::Agent(recipient.agent_id),
                correlation_id: None,
                ttl_ms,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "retained ordinary peer evidence".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now,
        )
        .unwrap()
}

/// Proves actual native children remain responsive after the deferred sweep.
/// Echo is disabled before readiness, so the returned marker is cat output,
/// not local terminal echo or a cached pane image. Processes are retired only
/// after this liveness proof, without modifying the actor's conversation owner.
async fn prove_live_peer_panes(handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle) {
    let mut processes = handle
        .take_running_pane_process_instances_for_adapter(8)
        .await
        .unwrap();
    assert_eq!(processes.len(), 2);
    for (instance, process) in &mut processes {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut output = Vec::new();
            loop {
                output.extend(process.read_available_output(4096).unwrap());
                if String::from_utf8_lossy(&output).contains("peer-ready") {
                    break;
                }
                assert!(process.poll_exit().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let marker = format!("bookkeeping-live-{}", instance.pane_id);
        process
            .write_input(format!("{marker}\n").as_bytes())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut output = Vec::new();
            loop {
                output.extend(process.read_available_output(4096).unwrap());
                if String::from_utf8_lossy(&output).contains(&marker) {
                    break;
                }
                assert!(process.poll_exit().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        process.terminate(Duration::from_millis(10)).unwrap();
    }
}
