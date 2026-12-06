//! Agent conversation lifecycle tests.

use super::*;

/// Verifies that `/new` is a live agent-shell mutation rather than a generic
/// runtime-required placeholder. A fresh conversation id with zero transcript
/// entries must replace the active pane's completed conversation while keeping
/// the shell visible for the next prompt.
#[test]
fn runtime_agent_shell_new_command_starts_fresh_conversation() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .start_turn("%1", "turn-previous")
        .unwrap();
    service
        .agent_shell_store_mut()
        .finish_turn("%1", "turn-previous")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let retained_turn = AgentTurnRecord {
        turn_id: "turn-retained-cache-chain".to_string(),
        conversation_id: old_session.clone(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 1,
        deadline_at_unix_millis: 0,
        policy_profile: "default".to_string(),
        model_profile: "default".to_string(),
        parent_turn_id: None,
        cooperation_mode: None,
        state: AgentTurnState::Completed,
        initial_capability: None,
    };
    service.retain_agent_provider_request_chain(
        &retained_turn,
        runtime_model_request_fixture(&retained_turn.turn_id),
    );
    assert!(service.agent_conversation_has_provider_request_chain_for_tests(&old_session));

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-new","method":"agent/shell/command","params":{"idempotency_key":"agent-new","input":"/new"}}"#,
        &primary,
    );

    assert!(response.contains(r#""kind":"mutated""#), "{response}");
    assert!(response.contains(r#""command":"new""#), "{response}");
    assert!(response.contains("new=true"), "{response}");
    assert!(response.contains("transcript_entries=0"), "{response}");
    assert!(!response.contains("requires_runtime"), "{response}");
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_ne!(session.session_id, old_session);
    assert_eq!(session.transcript_entries, 0);
    assert_eq!(session.visibility, AgentShellVisibility::Visible);
    assert!(!service.agent_conversation_has_provider_request_chain_for_tests(&old_session));
}

/// Verifies `/objective` persists a normalized user selection, immediately
/// publishes it through the pane MMP identity, rejects automatic replacement,
/// and clears both durable precedence and the published identity explicitly.
#[test]
fn runtime_objective_command_persists_publishes_and_clears_user_precedence() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-objective-command"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();

    let set = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-set","method":"agent/shell/command","params":{"idempotency_key":"objective-set","input":"/objective  Ship\tthe objective "}}"#,
        &primary,
    );
    assert!(set.contains("source=user"), "{set}");
    assert_eq!(
        transcript_store
            .user_objective(&conversation_id)
            .unwrap()
            .as_deref(),
        Some("Ship the objective")
    );
    let agent_id = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    assert_eq!(
        service
            .message_service()
            .registered_identity(&agent_id)
            .and_then(|identity| identity.objective.as_deref()),
        Some("Ship the objective")
    );
    // Metadata and MMP publication above remain immediate. Only the optional
    // display-cache assertion below waits for explicitly driven worker work.
    service.flush_objective_mirrors_for_tests();
    assert_eq!(
        transcript_store
            .session_objective_mirror(&conversation_id)
            .unwrap()
            .map(|mirror| mirror.objective),
        Some("Ship the objective".to_string()),
        "the settled optional mirror must reflect the immediate MMP publication"
    );
    let prepared = service
        .runtime_agent_effective_objective(&conversation_id, Some("Automatic replacement"))
        .expect("durable objective metadata");
    assert!(!service.publish_prepared_runtime_agent_objective("agent-%1", prepared.as_deref()));

    let clear = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-clear","method":"agent/shell/command","params":{"idempotency_key":"objective-clear","input":"/objective --clear"}}"#,
        &primary,
    );
    assert!(clear.contains("cleared=true"), "{clear}");
    assert_eq!(
        transcript_store.user_objective(&conversation_id).unwrap(),
        None
    );
    assert!(
        service
            .message_service()
            .registered_identity(&agent_id)
            .and_then(|identity| identity.objective.as_deref())
            .is_none()
    );
    service.flush_objective_mirrors_for_tests();
    assert!(
        transcript_store
            .session_objective_mirror(&conversation_id)
            .unwrap()
            .is_none()
    );
}

/// Verifies an explicit objective set and clear synchronize every live durable
/// pane identity bound to the same conversation.
#[test]
fn runtime_objective_command_synchronizes_all_live_conversation_panes() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-objective-two-pane"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let pane_two = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .agent_shell_store_mut()
        .enter_or_resume(pane_two.as_str())
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation(pane_two.as_str(), &conversation_id, 0)
        .unwrap();
    let pane_one_agent = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    let pane_two_agent = mez_core::ids::AgentId::opaque(format!("agent-{pane_two}")).unwrap();

    let set = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-set-both","method":"agent/shell/command","params":{"idempotency_key":"objective-set-both","input":"/objective Shared objective"}}"#,
        &primary,
    );
    assert!(set.contains("source=user"), "{set}");
    for agent_id in [&pane_one_agent, &pane_two_agent] {
        assert_eq!(
            service
                .message_service()
                .registered_identity(agent_id)
                .and_then(|identity| identity.objective.as_deref()),
            Some("Shared objective")
        );
    }

    let clear = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-clear-both","method":"agent/shell/command","params":{"idempotency_key":"objective-clear-both","input":"/objective --clear"}}"#,
        &primary,
    );
    assert!(clear.contains("cleared=true"), "{clear}");
    for agent_id in [&pane_one_agent, &pane_two_agent] {
        assert!(
            service
                .message_service()
                .registered_identity(agent_id)
                .and_then(|identity| identity.objective.as_deref())
                .is_none()
        );
    }
}

/// Verifies an objective command reports success and synchronizes every live
/// pane without rereading metadata after its durable commit.
///
/// The injected probe fails the second public objective read. The command's
/// initial inspection consumes the first read, so any post-commit reread would
/// report failure before MMP synchronization. Carrying the normalized committed
/// value lets the command succeed and leaves the probe to prove that no second
/// read occurred before both pane identities were updated.
#[test]
fn runtime_objective_command_avoids_post_commit_metadata_read_and_synchronizes_identities() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-objective-post-rename"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let pane_two = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .agent_shell_store_mut()
        .enter_or_resume(pane_two.as_str())
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation(pane_two.as_str(), &conversation_id, 0)
        .unwrap();
    transcript_store.fail_second_subsequent_user_objective_read();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-post-rename","method":"agent/shell/command","params":{"idempotency_key":"objective-post-rename","input":"/objective Commit through rename"}}"#,
        &primary,
    );

    assert!(response.contains("source=user"), "{response}");
    assert_eq!(
        transcript_store.user_objective_read_failure_countdown(),
        1,
        "the command must perform its pre-save inspection without rereading after commit"
    );
    let metadata = std::fs::read_to_string(
        transcript_store
            .presentation_path(&conversation_id)
            .unwrap()
            .with_file_name("metadata.json"),
    )
    .unwrap();
    assert!(metadata.contains("Commit through rename"), "{metadata}");
    for agent_id in [
        mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap(),
        mez_core::ids::AgentId::opaque(format!("agent-{pane_two}")).unwrap(),
    ] {
        assert_eq!(
            service
                .message_service()
                .registered_identity(&agent_id)
                .and_then(|identity| identity.objective.as_deref()),
            Some("Commit through rename")
        );
    }
}

/// Verifies `/objective` synchronizes every live identity after its metadata
/// replacement commits even when removal of the legacy-promotion journal fails.
///
/// The journal is recovery bookkeeping, not the objective commit boundary. A
/// failed cleanup must leave the normalized value durable and publish it to all
/// panes; startup replay then consumes the retained promotion journal
/// idempotently without changing that value.
#[test]
fn runtime_objective_command_survives_committed_journal_cleanup_failure() {
    let root = temp_root("runtime-objective-journal-cleanup");
    let _ = std::fs::remove_dir_all(&root);
    let transcript_store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "legacy-objective-journal";
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: conversation_id.to_string(),
            sequence: 1,
            created_at_unix_seconds: 11,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "legacy objective".to_string(),
        })
        .unwrap();
    std::fs::rename(
        root.join(conversation_id).join("history.tsv"),
        root.join(format!("{conversation_id}.tsv")),
    )
    .unwrap();
    std::fs::remove_dir_all(root.join(conversation_id)).unwrap();
    transcript_store.initialize(10).unwrap();
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let pane_two = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", conversation_id, 1)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume(pane_two.as_str())
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation(pane_two.as_str(), conversation_id, 1)
        .unwrap();
    transcript_store.fail_next_archive_recovery_journal_removal();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-journal-cleanup","method":"agent/shell/command","params":{"idempotency_key":"objective-journal-cleanup","input":"/objective Durable after journal cleanup failure"}}"#,
        &primary,
    );

    assert!(response.contains("source=user"), "{response}");
    assert_eq!(
        transcript_store
            .user_objective(conversation_id)
            .unwrap()
            .as_deref(),
        Some("Durable after journal cleanup failure")
    );
    for agent_id in [
        mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap(),
        mez_core::ids::AgentId::opaque(format!("agent-{pane_two}")).unwrap(),
    ] {
        assert_eq!(
            service
                .message_service()
                .registered_identity(&agent_id)
                .and_then(|identity| identity.objective.as_deref()),
            Some("Durable after journal cleanup failure")
        );
    }
    assert!(
        root.join(".archive-recovery")
            .join(format!("{conversation_id}.json"))
            .is_file()
    );
    AgentTranscriptStore::new(root.clone())
        .initialize(20)
        .unwrap();
    AgentTranscriptStore::new(root.clone())
        .initialize(30)
        .unwrap();
    assert_eq!(
        AgentTranscriptStore::new(root.clone())
            .user_objective(conversation_id)
            .unwrap()
            .as_deref(),
        Some("Durable after journal cleanup failure")
    );
    assert!(
        !root
            .join(".archive-recovery")
            .join(format!("{conversation_id}.json"))
            .exists()
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies binding a second pane to an unpinned live conversation only refreshes
/// that pane identity, preserving a sibling's automatic objective.
#[test]
fn runtime_conversation_binding_preserves_sibling_automatic_objective() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-objective-bind-sibling"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let pane_two = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .sync_runtime_agent_objective_for_conversation("%1", &conversation_id)
        .unwrap();
    let pane_one_agent = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    assert!(
        service.publish_prepared_runtime_agent_objective(
            "agent-%1",
            Some("Sibling automatic objective")
        )
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume(pane_two.as_str())
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation(pane_two.as_str(), &conversation_id, 0)
        .unwrap();
    service
        .sync_runtime_agent_objective_for_conversation(pane_two.as_str(), &conversation_id)
        .unwrap();

    assert_eq!(
        service
            .message_service()
            .registered_identity(&pane_one_agent)
            .and_then(|identity| identity.objective.as_deref()),
        Some("Sibling automatic objective")
    );
}

/// Verifies bare `/objective` distinguishes automatic publication, an explicit
/// user selection, and no published value after an explicit clear.
#[test]
fn runtime_objective_command_reports_user_automatic_and_none_sources() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-objective-sources"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .start_agent_prompt_turn("%1", "Publish an automatic objective")
        .unwrap();

    let automatic = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-automatic","method":"agent/shell/command","params":{"idempotency_key":"objective-automatic","input":"/objective"}}"#,
        &primary,
    );
    assert!(automatic.contains("source=automatic"), "{automatic}");

    let user = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-user","method":"agent/shell/command","params":{"idempotency_key":"objective-user","input":"/objective User-selected objective"}}"#,
        &primary,
    );
    assert!(user.contains("source=user"), "{user}");
    let user_query = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-user-query","method":"agent/shell/command","params":{"idempotency_key":"objective-user-query","input":"/objective"}}"#,
        &primary,
    );
    assert!(user_query.contains("source=user"), "{user_query}");

    let cleared = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-none","method":"agent/shell/command","params":{"idempotency_key":"objective-none","input":"/objective --clear"}}"#,
        &primary,
    );
    assert!(cleared.contains("cleared=true"), "{cleared}");
    let none = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-none-query","method":"agent/shell/command","params":{"idempotency_key":"objective-none-query","input":"/objective"}}"#,
        &primary,
    );
    assert!(none.contains("source=none"), "{none}");
}

/// Verifies a fresh conversation clears the pane identity rather than leaking
/// a previously published durable user objective into the new conversation.
#[test]
fn runtime_new_conversation_clears_previous_user_objective_from_mmp_identity() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-objective-new"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prior_conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .save_user_objective(&prior_conversation, Some("Do not leak this objective"))
        .unwrap();
    service
        .sync_runtime_agent_objective_for_conversation("%1", &prior_conversation)
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"objective-new","method":"agent/shell/command","params":{"idempotency_key":"objective-new","input":"/new"}}"#,
        &primary,
    );
    assert!(response.contains("new=true"), "{response}");
    let fresh_conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert_ne!(fresh_conversation, prior_conversation);
    let agent_id = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    assert!(
        service
            .message_service()
            .registered_identity(&agent_id)
            .and_then(|identity| identity.objective.as_deref())
            .is_none()
    );
}

/// Verifies default `/loop` reuses the current pane conversation for the first
/// work iteration.
///
/// In-place iteration is the default mode, so the first loop work turn should
/// prompt the model in the already-active session instead of rebinding to a
/// forked transcript.
#[test]
fn runtime_agent_loop_reuses_current_conversation_by_default() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-reuse"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: old_session.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "review this document".to_string(),
        })
        .unwrap();

    let outcome = service
        .execute_agent_shell_loop_command("%1", "/loop review this document")
        .unwrap();

    assert!(matches!(
        outcome,
        crate::runtime::AgentShellCommandOutcome::Mutated { .. }
    ));
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(session.session_id, old_session);
    assert_eq!(session.visibility, AgentShellVisibility::Visible);
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .visible_lines()
        .join("\n");
    assert!(
        pane_text.contains("user> /loop review this document"),
        "{pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies `/loop --fork` rotates the pane to a fresh ephemeral conversation
/// before the first work iteration starts.
///
/// Fork-mode loop attempts need isolated model context without creating saved
/// conversations. This regression keeps the work conversation runtime-only and
/// checkpoints the parent conversation as the resumable pane binding.
#[test]
fn runtime_agent_loop_fork_option_starts_first_iteration_in_ephemeral_conversation() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-fork"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: old_session.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "review this document".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();

    let outcome = service
        .execute_agent_shell_loop_command("%1", "/loop --fork review this document")
        .unwrap();

    assert!(matches!(
        outcome,
        crate::runtime::AgentShellCommandOutcome::Mutated { .. }
    ));
    let loop_session = {
        let session = service.agent_shell_store().get("%1").unwrap();
        assert_ne!(session.session_id, old_session);
        assert!(session.ephemeral);
        assert_eq!(
            session
                .ephemeral_transcript_source_conversation_id
                .as_deref(),
            Some(old_session.as_str())
        );
        assert_eq!(session.ephemeral_transcript_source_entries, 1);
        assert_eq!(session.transcript_entries, 0);
        assert_eq!(session.visibility, AgentShellVisibility::Visible);
        session.session_id.clone()
    };
    assert!(transcript_store.summary(&loop_session).unwrap().is_none());
    let saved = transcript_store.list().unwrap();
    assert!(
        saved
            .iter()
            .any(|summary| summary.conversation_id == old_session)
    );
    assert!(
        !saved
            .iter()
            .any(|summary| summary.conversation_id == loop_session)
    );
    service.checkpoint_agent_session_metadata().unwrap();
    let metadata = transcript_store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    assert_eq!(metadata.len(), 1, "{metadata:#?}");
    assert_eq!(metadata[0].conversation_id, old_session);
    assert_eq!(metadata[0].transcript_entries, 1);
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .visible_lines()
        .join("\n");
    assert!(
        pane_text.contains("user> /loop --fork review this document"),
        "{pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies an ephemeral fork replays the complete parent projection, including
/// typed routed handoff context, captured at fork time without leaking later
/// parent records.
///
/// A routed or loop worker must receive both the summarized handoff and visible
/// parent answer. A recent-tail read would replace captured records with later
/// parent content instead of honoring the fork high-water mark.
#[test]
fn runtime_agent_loop_fork_context_honors_captured_parent_high_water_mark() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-fork-replay"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let parent_conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: parent_conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "captured-parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "captured parent message".to_string(),
        })
        .unwrap();
    let handoff = r#"{"version":1,"result_summary":"captured routed summary"}"#;
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: parent_conversation_id.clone(),
            sequence: 2,
            created_at_unix_seconds: 1,
            role: TranscriptRole::System,
            turn_id: "captured-parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: mez_agent::TranscriptContextEvent::RoutedHandoff {
                content: handoff.to_string(),
            }
            .to_transcript_content(),
        })
        .unwrap();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: parent_conversation_id.clone(),
            sequence: 3,
            created_at_unix_seconds: 1,
            role: TranscriptRole::Assistant,
            turn_id: "captured-parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "captured parent presentation".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 3)
        .unwrap();
    service
        .execute_agent_shell_loop_command("%1", "/loop --fork continue")
        .unwrap();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: parent_conversation_id,
            sequence: 4,
            created_at_unix_seconds: 2,
            role: TranscriptRole::User,
            turn_id: "later-parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "later parent message".to_string(),
        })
        .unwrap();

    let context = service
        .agent_context_for_pane_prompt("%1", "continue", 0)
        .unwrap();
    let replay = context
        .blocks()
        .iter()
        .filter(|block| block.source == ContextSourceKind::TranscriptUser)
        .map(|block| block.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(replay.contains("captured parent message"), "{replay}");
    assert!(!replay.contains("later parent message"), "{replay}");
    assert!(context.blocks().iter().any(|block| {
        block.source == ContextSourceKind::RoutedHandoff
            && block.label == "routed worker handoff context"
            && block.content == handoff
    }));
    assert!(context.blocks().iter().any(|block| {
        block.source == ContextSourceKind::TranscriptAssistant
            && block.content == "captured parent presentation"
    }));
    let captured = service
        .prepare_subagent_fork_read_work("agent-%1")
        .unwrap()
        .unwrap();
    let session = service.agent_shell_store().get("%1").unwrap().clone();
    if let Some(turn_id) = session.running_turn_id.as_deref() {
        service
            .agent_shell_store_mut()
            .finish_turn("%1", turn_id)
            .unwrap();
    }
    service
        .agent_shell_store_mut()
        .bind_ephemeral_conversation_with_lineage_and_transcript_source(
            "%1",
            session.session_id,
            session.transcript_entries,
            None,
            Some("different-parent-history".to_string()),
            session.ephemeral_transcript_source_entries,
        )
        .unwrap();
    let error = captured.check_owner(&service).unwrap_err();
    assert!(
        error.message().contains("parent conversation changed"),
        "{error}"
    );
}

/// Verifies `/loop --fork` can start from a pane conversation that has no
/// persisted transcript entries yet.
///
/// The fork-mode loop controller forks each iteration from the parent pane conversation.
/// A brand-new pane may not have any saved transcript rows, so the first loop
/// iteration still needs a fresh conversation id instead of failing the fork.
#[test]
fn runtime_agent_loop_fork_option_starts_when_parent_conversation_has_no_saved_entries() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-empty-parent"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();

    let outcome = service
        .execute_agent_shell_loop_command("%1", "/loop --fork review this document")
        .unwrap();

    assert!(matches!(
        outcome,
        crate::runtime::AgentShellCommandOutcome::Mutated { .. }
    ));
    let loop_session = {
        let session = service.agent_shell_store().get("%1").unwrap();
        assert_ne!(session.session_id, old_session);
        assert!(session.ephemeral);
        assert_eq!(
            session
                .ephemeral_transcript_source_conversation_id
                .as_deref(),
            Some(old_session.as_str())
        );
        assert_eq!(session.ephemeral_transcript_source_entries, 0);
        assert_eq!(session.transcript_entries, 0);
        assert_eq!(session.visibility, AgentShellVisibility::Visible);
        session.session_id.clone()
    };
    assert!(transcript_store.summary(&loop_session).unwrap().is_none());
    service.checkpoint_agent_session_metadata().unwrap();
    let metadata = transcript_store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    assert_eq!(metadata.len(), 1, "{metadata:#?}");
    assert_eq!(metadata[0].conversation_id, old_session);
    assert_eq!(metadata[0].transcript_entries, 0);
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies `/loop --new` starts the first iteration in a fresh ephemeral
/// conversation with no parent transcript source and honors a per-command
/// loop-limit override.
///
/// New-mode loop attempts must isolate each work iteration from both the
/// current pane conversation and any parent transcript fork while still
/// restoring the parent conversation as the durable pane binding.
#[test]
fn runtime_agent_loop_new_option_starts_first_iteration_in_fresh_ephemeral_conversation() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-new"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: old_session.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "review this document".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();

    let outcome = service
        .execute_agent_shell_loop_command("%1", "/loop --new --limit 3 review this document")
        .unwrap();

    assert!(matches!(
        outcome,
        crate::runtime::AgentShellCommandOutcome::Mutated { .. }
    ));
    let loop_state = service.agent_loop_state("%1").unwrap();
    assert_eq!(
        loop_state.mode,
        crate::runtime::agent_state::RuntimeAgentLoopMode::NewEachIteration
    );
    assert_eq!(loop_state.max_iterations, 3);
    let loop_session = {
        let session = service.agent_shell_store().get("%1").unwrap();
        assert_ne!(session.session_id, old_session);
        assert!(session.ephemeral);
        assert!(
            session
                .ephemeral_transcript_source_conversation_id
                .is_none()
        );
        assert_eq!(session.ephemeral_transcript_source_entries, 0);
        assert_eq!(session.transcript_entries, 0);
        assert_eq!(session.visibility, AgentShellVisibility::Visible);
        session.session_id.clone()
    };
    assert!(transcript_store.summary(&loop_session).unwrap().is_none());
    let saved = transcript_store.list().unwrap();
    assert!(
        saved
            .iter()
            .any(|summary| summary.conversation_id == old_session)
    );
    assert!(
        !saved
            .iter()
            .any(|summary| summary.conversation_id == loop_session)
    );
    service.checkpoint_agent_session_metadata().unwrap();
    let metadata = transcript_store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    assert_eq!(metadata.len(), 1, "{metadata:#?}");
    assert_eq!(metadata[0].conversation_id, old_session);
    assert_eq!(metadata[0].transcript_entries, 1);
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .visible_lines()
        .join("\n");
    assert!(
        pane_text.contains("user> /loop --new --limit 3 review this document"),
        "{pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies ephemeral loop modes restore the exact parent agent screen and
/// agent-surface copy state when the logical loop returns to its parent.
#[test]
fn runtime_agent_loop_ephemeral_modes_restore_parent_projection() {
    for command in [
        "/loop --fork review this document",
        "/loop --new review this document",
    ] {
        let transcript_store =
            AgentTranscriptStore::new(temp_root("runtime-agent-loop-objective-restore"));
        let mut service = test_runtime_service_with_size(Size::new(20, 4).unwrap());
        service.set_agent_transcript_store(transcript_store.clone());
        let pane_id = service.active_pane_id().unwrap().to_string();
        let parent_conversation = service
            .agent_shell_store_mut()
            .enter_or_resume(&pane_id)
            .unwrap()
            .session_id
            .clone();
        service.ensure_primary_agent_name(&pane_id).unwrap();
        let parent_name = service
            .primary_agent_display_name(&pane_id)
            .unwrap()
            .to_string();
        let parent_names = service.snapshot_primary_agent_names();
        transcript_store
            .save_user_objective(&parent_conversation, Some("Restore the parent objective"))
            .unwrap();
        service
            .sync_runtime_agent_objective_for_conversation(&pane_id, &parent_conversation)
            .unwrap();
        let mut parent_screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 20).unwrap();
        parent_screen
            .feed(b"parent one\r\nparent two\r\nparent three\r\nparent four\r\nparent five");
        service.set_agent_pane_screen(&pane_id, &parent_conversation, parent_screen);
        let parent_screen = service.agent_pane_screen(&pane_id).unwrap().clone();
        let parent_copy_state = {
            let copy_mode = service.ensure_active_copy_mode(&pane_id).unwrap();
            copy_mode.scroll_to_top();
            copy_mode
                .select_range(
                    CopyPosition { line: 0, column: 0 },
                    CopyPosition { line: 0, column: 5 },
                )
                .unwrap();
            (copy_mode.scroll_top(), copy_mode.selection())
        };

        service
            .execute_agent_shell_loop_command(&pane_id, command)
            .unwrap();
        assert_ne!(
            service
                .agent_shell_store()
                .get(&pane_id)
                .unwrap()
                .session_id,
            parent_conversation
        );
        let stopped = service.stop_agent_turn_for_pane(&pane_id).unwrap();
        assert!(!stopped.turn_id.is_empty());

        assert_eq!(
            service
                .agent_shell_store()
                .get(&pane_id)
                .unwrap()
                .session_id,
            parent_conversation
        );
        assert_eq!(service.agent_pane_screen(&pane_id).unwrap(), &parent_screen);
        assert_eq!(
            service.primary_agent_display_name(&pane_id),
            Some(parent_name.as_str())
        );
        assert_eq!(service.snapshot_primary_agent_names(), parent_names);
        let agent_id = mez_core::ids::AgentId::opaque(format!("agent-{pane_id}")).unwrap();
        assert_eq!(
            service
                .message_service()
                .registered_identity(&agent_id)
                .and_then(|identity| identity.objective.as_deref()),
            Some("Restore the parent objective"),
            "{command} must restore the parent MMP identity before immediate messaging"
        );
        let agent_key = service.copy_mode_key(&pane_id, crate::runtime::PaneSurfaceKind::Agent);
        assert_eq!(
            service
                .active_copy_modes()
                .get(&agent_key)
                .map(|copy_mode| (copy_mode.scroll_top(), copy_mode.selection())),
            Some(parent_copy_state)
        );
    }
}

/// Verifies forked and fresh loop iterations restore the parent catalog rather
/// than recapturing a live configuration change after their ephemeral binding.
/// The loop controller owns the durable parent snapshot while each temporary
/// iteration remains free to capture its own session boundary catalog.
#[test]
fn runtime_agent_loop_ephemeral_modes_restore_parent_catalog_after_config_change() {
    for command in ["/loop --fork inspect", "/loop --new inspect"] {
        let mut service = test_runtime_service();
        let pane_id = service.active_pane_id().unwrap().to_string();
        let parent_actions = mez_agent::AllowedActionSet::from_actions([
            mez_agent::AllowedAction::Say,
            mez_agent::AllowedAction::ShellCommand,
        ]);
        service.set_agent_enabled_actions(parent_actions.clone());
        service
            .agent_shell_store_mut()
            .enter_or_resume(&pane_id)
            .unwrap();

        service
            .execute_agent_shell_loop_command(&pane_id, command)
            .unwrap();
        assert_eq!(
            service
                .agent_shell_store()
                .get(&pane_id)
                .and_then(|session| session.allowed_actions.as_ref()),
            Some(&parent_actions),
            "{command} should snapshot its first ephemeral iteration"
        );

        service.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());
        service.stop_agent_turn_for_pane(&pane_id).unwrap();

        assert_eq!(
            service
                .agent_shell_store()
                .get(&pane_id)
                .and_then(|session| session.allowed_actions.as_ref()),
            Some(&parent_actions),
            "{command} must restore the durable parent catalog"
        );
    }
}

/// Verifies an ephemeral loop checkpoint saves the parent catalog and restart
/// restores that durable catalog instead of the temporary iteration catalog.
#[test]
fn runtime_agent_loop_checkpoint_restart_restores_parent_catalog() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-loop-catalog-restart"));
    let mut service = test_runtime_service();
    let parent_actions = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    service.set_agent_enabled_actions(parent_actions.clone());
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_loop_command("%1", "/loop --fork inspect")
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();

    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());
    restarted.set_agent_transcript_store(transcript_store);
    assert_eq!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .unwrap(),
        1
    );
    assert_eq!(
        restarted
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.allowed_actions.as_ref()),
        Some(&parent_actions)
    );
}

/// A checkpointed count can recover from an accepted exact receipt when the
/// process exits before its transcript worker writes the archive.
#[test]
fn runtime_restore_replays_accepted_transcript_receipt() {
    let store = AgentTranscriptStore::new(temp_root("accepted-counted-transcript"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let entry = TranscriptEntry {
        conversation_id: conversation,
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-accepted".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted before worker".to_string(),
    };
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&entry), 1)
        .unwrap();

    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_transcript_store(store.clone());
    assert_eq!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .unwrap(),
        1
    );
    assert_eq!(store.inspect(&entry.conversation_id).unwrap(), vec![entry]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// A restored nonzero transcript count cannot turn a missing historical
/// archive into an empty conversation, even when presentation is absent.
#[test]
fn runtime_restore_rejects_missing_counted_transcript() {
    let store = AgentTranscriptStore::new(temp_root("missing-counted-transcript"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();

    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_transcript_store(store);
    assert!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .is_err()
    );
    assert!(restarted.agent_shell_store().get("%1").is_none());
}

/// A partial durable archive cannot satisfy a checkpoint that recorded more
/// accepted transcript rows before the persistence worker finished writing.
#[test]
fn runtime_restore_rejects_partial_counted_transcript() {
    let store = AgentTranscriptStore::new(temp_root("partial-counted-transcript"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 2)
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();
    store
        .append(&TranscriptEntry {
            conversation_id: conversation,
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-partial".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "only committed row".to_string(),
        })
        .unwrap();

    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_transcript_store(store);
    assert!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .is_err()
    );
    assert!(restarted.agent_shell_store().get("%1").is_none());
}

/// A high tail sequence does not prove that every checkpointed row survived.
#[test]
fn runtime_restore_rejects_gapped_counted_transcript() {
    let store = AgentTranscriptStore::new(temp_root("gapped-counted-transcript"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 2)
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();
    for sequence in [1, 3] {
        store
            .append(&TranscriptEntry {
                conversation_id: conversation.clone(),
                sequence,
                created_at_unix_seconds: sequence,
                role: TranscriptRole::User,
                turn_id: format!("turn-{sequence}"),
                agent_id: "agent-%1".to_string(),
                pane_id: "%1".to_string(),
                content: format!("row {sequence}"),
            })
            .unwrap();
    }
    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_transcript_store(store);
    assert!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .is_err()
    );
    assert!(restarted.agent_shell_store().get("%1").is_none());
}

/// Verifies that `/clear` follows the spec-level behavior of clearing the live
/// viewport while preserving pane logs and starting a fresh visible
/// conversation.
#[test]
fn runtime_agent_shell_clear_command_resets_conversation_and_terminal_view() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 3).unwrap(), 10).unwrap();
    screen.feed(b"old visible text");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .start_turn("%1", "turn-previous")
        .unwrap();
    service
        .agent_shell_store_mut()
        .finish_turn("%1", "turn-previous")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-clear","method":"agent/shell/command","params":{"idempotency_key":"agent-clear","input":"/clear"}}"#,
        &primary,
    );

    assert!(response.contains(r#""kind":"mutated""#), "{response}");
    assert!(response.contains(r#""command":"clear""#), "{response}");
    assert!(response.contains("new=true"), "{response}");
    assert!(
        response.contains("terminal_view_cleared=true"),
        "{response}"
    );
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_ne!(session.session_id, old_session);
    assert_eq!(session.transcript_entries, 0);
    assert_eq!(session.visibility, AgentShellVisibility::Visible);
    assert!(
        service
            .pane_screen("%1")
            .unwrap()
            .visible_lines()
            .iter()
            .all(|line| line.trim().is_empty()),
        "{:?}",
        service.pane_screen("%1").unwrap().visible_lines()
    );
    assert!(
        service
            .process_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .contains("old visible text")
    );
}

/// Verifies pane token usage is accumulated across conversations in one pane.
///
/// The `/status` pane token section is labeled as pane-scoped user-visible
/// accounting. Starting a fresh conversation in the same pane must not hide
/// earlier provider usage from that pane-lifetime total.
#[test]
fn runtime_agent_shell_status_pane_tokens_survive_conversation_switch() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let profile = runtime_model_profile("openai", "gpt-fast");
    let first_usage = mez_agent::ModelTokenUsage {
        input_tokens: 120,
        output_tokens: 34,
        reasoning_tokens: 9,
        cached_input_tokens: Some(80),
        cache_write_input_tokens: None,
    };
    service.record_agent_provider_token_usage_with_profile(
        "%1",
        first_usage,
        first_usage,
        Some(&profile),
    );
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "status-pane-session-2", 0)
        .unwrap();
    let second_usage = mez_agent::ModelTokenUsage {
        input_tokens: 40,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_input_tokens: None,
        cache_write_input_tokens: None,
    };
    service.record_agent_provider_token_usage_with_profile(
        "%1",
        second_usage,
        second_usage,
        Some(&profile),
    );

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-status-pane-tokens","method":"agent/shell/command","params":{"idempotency_key":"agent-status-pane-tokens","input":"/status"}}"#,
        &primary,
    );

    assert!(
        response.contains("### Pane Agent Token Usage"),
        "{response}"
    );
    assert!(
        response.contains("| openai | gpt-fast | 160 | unknown | 34 | 9 | unknown |"),
        "{response}"
    );
}

/// Verifies stopping an active turn retains its exact canonical chronology so
/// the next prompt continues after the interrupted prompt, assistant response,
/// and settled evidence instead of receiving only a synthetic summary.
#[test]
fn runtime_interrupted_turn_prompt_is_persisted_for_continuation_context() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-interrupted-turn"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let environment_root = temp_root("runtime-interrupted-turn-environment");
    service.set_pane_environment_signature_for_tests(
        "%1",
        test_environment_signature(&environment_root),
    );
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();

    let interrupted = service
        .start_agent_prompt_turn("%1", "repair the interrupted defect")
        .unwrap();
    let group = mez_agent::ContextExecutionGroupId::new("interrupted-root-execution").unwrap();
    let interrupted_context = service
        .agent_turn_contexts_mut()
        .get_mut(&interrupted.turn_id)
        .unwrap();
    interrupted_context
        .append_assistant_event(
            "assistant response before interruption",
            "inspection found the owning context assembly path",
            group.clone(),
        )
        .unwrap();
    interrupted_context
        .append_evidence_event(
            ContextSourceKind::ActionResult,
            "action result before interruption",
            "the focused inspection completed",
            group,
            None,
            true,
        )
        .unwrap();
    service.stop_agent_turn_for_pane("%1").unwrap();

    let entries = transcript_store.inspect(&conversation_id).unwrap();
    assert_eq!(entries.len(), 6, "{entries:#?}");
    assert_eq!(entries[0].role, TranscriptRole::System);
    assert_eq!(entries[0].turn_id, interrupted.turn_id);
    assert!(
        matches!(
            mez_agent::TranscriptContextEvent::from_transcript_content(&entries[0].content),
            Some(mez_agent::TranscriptContextEvent::EnvironmentSnapshot { .. })
        ),
        "{entries:#?}"
    );
    for (entry, expected_source, expected_content) in [
        (
            &entries[2],
            ContextSourceKind::TranscriptAssistant,
            "inspection found the owning context assembly path",
        ),
        (
            &entries[3],
            ContextSourceKind::ActionResult,
            "the focused inspection completed",
        ),
    ] {
        let Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
            source, content, ..
        }) = mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content)
        else {
            panic!("expected exact execution block: {entry:#?}");
        };
        assert_eq!(source, expected_source);
        assert_eq!(content, expected_content);
    }
    assert!(
        mez_agent::transcript::TranscriptExecutionStateRecord::from_transcript_content(
            &entries[4].content
        )
        .unwrap()
        .is_some()
    );
    assert_eq!(entries[5].role, TranscriptRole::System);
    assert!(
        entries[5].content.contains("interrupted_turn"),
        "{entries:#?}"
    );
    assert!(entries[5].content.contains("repair the interrupted defect"));
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == interrupted.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Interrupted)
    );

    let continuation = service.start_agent_prompt_turn("%1", "Continue").unwrap();
    let context = service
        .agent_turn_contexts()
        .get(&continuation.turn_id)
        .unwrap();
    let marker = mez_agent::transcript::TranscriptContextRecord::from_transcript_content(
        &entries[5].content,
    )
    .unwrap()
    .unwrap();
    let (marker, marker_record, _) = marker.into_parts();
    let mez_agent::TranscriptContextEvent::InterruptedTurn {
        event_sequence: Some(marker_sequence),
        ..
    } = marker
    else {
        panic!("expected an interruption marker with its original sequence");
    };
    let matching_markers = context
        .chronology()
        .iter()
        .filter(|event| event.record().occurrence_id() == marker_record.occurrence_id())
        .collect::<Vec<_>>();
    assert_eq!(matching_markers.len(), 1, "{:#?}", context.blocks());
    assert_eq!(
        matching_markers[0].block().label,
        "interrupted turn context"
    );
    assert_eq!(matching_markers[0].sequence().get(), marker_sequence);
    assert!(context.chronology().last().unwrap().sequence().get() > marker_sequence);
    let retained = context
        .blocks()
        .iter()
        .filter(|block| {
            [
                "repair the interrupted defect",
                "inspection found the owning context assembly path",
                "the focused inspection completed",
                "Continue",
            ]
            .contains(&block.content.as_str())
        })
        .map(|block| (block.source, block.content.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        retained,
        vec![
            (
                ContextSourceKind::UserInstruction,
                "repair the interrupted defect"
            ),
            (
                ContextSourceKind::TranscriptAssistant,
                "inspection found the owning context assembly path"
            ),
            (
                ContextSourceKind::ActionResult,
                "the focused inspection completed"
            ),
            (ContextSourceKind::UserInstruction, "Continue"),
        ],
        "{:#?}",
        context.blocks()
    );
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| block.label == "task environment snapshot")
            .count(),
        1,
        "{:#?}",
        context.blocks()
    );
    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(environment_root);
}

/// Verifies immediate continuation context includes an interrupted prompt while
/// adapter-owned transcript persistence is still queued.
///
/// Attached runtime commands can submit the next prompt before the persistence
/// worker appends the interruption record, so history hydration must include
/// canonical pending entries without treating cancelled work as completed.
#[test]
fn runtime_interrupted_turn_pending_transcript_is_visible_to_immediate_continuation() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-interrupted-turn-pending"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service.persistence.enable_transcript_adapter();
    service.set_agent_planning_enabled("%1", true);
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    service
        .start_agent_prompt_turn("%1", "repair the interrupted deferred defect")
        .unwrap();
    service.stop_agent_turn_for_pane("%1").unwrap();

    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert!(transcript_store.inspect(&conversation_id).is_err());

    assert!(service.start_agent_prompt_turn("%1", "Continue").is_err());
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    let history = work.execute();
    assert!(
        service
            .complete_bookkeeping_candidate(work, history)
            .unwrap()
    );
    let continuation = service.start_agent_prompt_turn("%1", "Continue").unwrap();
    let context = service
        .agent_turn_contexts()
        .get(&continuation.turn_id)
        .unwrap();
    let retained = context
        .blocks()
        .iter()
        .filter(|block| {
            ["repair the interrupted deferred defect", "Continue"].contains(&block.content.as_str())
        })
        .map(|block| (block.source, block.content.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        retained,
        vec![
            (
                ContextSourceKind::UserInstruction,
                "repair the interrupted deferred defect"
            ),
            (ContextSourceKind::UserInstruction, "Continue"),
        ],
        "{:#?}",
        context.blocks()
    );
    let plan_blocks = context
        .blocks()
        .iter()
        .filter(|block| block.label == "agent shell plan-only mode")
        .collect::<Vec<_>>();
    assert_eq!(plan_blocks.len(), 1, "{:#?}", context.blocks());
    assert!(plan_blocks[0].content.contains("state=enabled"));
    let side_effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let (presentations, persistence): (Vec<_>, Vec<_>) = side_effects
        .into_iter()
        .partition(|effect| matches!(effect, RuntimeSideEffect::PersistPresentationEntries { .. }));
    assert_eq!(presentations.len(), 3, "{presentations:#?}");
    assert!(
        matches!(
            persistence.as_slice(),
            [
                RuntimeSideEffect::PersistTranscriptEntries { .. },
                RuntimeSideEffect::PersistSavedSessionRetention {
                    protected_conversation_ids,
                    schedule_next: false,
                    ..
                },
                RuntimeSideEffect::PersistAgentSessionMetadata { .. }
            ] if protected_conversation_ids.contains(&conversation_id)
        ),
        "{persistence:#?}"
    );
    service.terminate_all_pane_processes().unwrap();
}
