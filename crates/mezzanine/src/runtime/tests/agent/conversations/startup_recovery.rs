//! Ordinary startup preserves refused bindings without installing broken history.

use super::*;

/// A valid child archive does not authorize restore without its original parent.
#[test]
fn runtime_initial_startup_withholds_persistent_child_of_refused_parent() {
    let root = temp_root("startup-refused-parent");
    let store = AgentTranscriptStore::new(root.clone());
    let mut source = test_runtime_service();
    source.set_agent_transcript_store(store.clone());
    let primary = source
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let child_pane = source
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    let parent = source
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let child = source
        .agent_shell_store_mut()
        .enter_or_resume(child_pane.as_str())
        .unwrap()
        .session_id
        .clone();
    let id = source.session.id.to_string();
    source.checkpoint_agent_session_metadata().unwrap();
    let mut records = store.load_agent_session_metadata(&id).unwrap();
    assert_eq!(records.len(), 2);
    for record in &mut records {
        record.transcript_entries = 1;
        record.persistent_subagent_owned = record.conversation_id == child;
    }
    let lineage = mez_agent::SubagentSessionLineage {
        parent_agent_id: "agent-%1".into(),
        root_agent_id: "agent-%1".into(),
        depth: 1,
        display_name: "persistent child".into(),
        terminal: false,
    };
    store
        .save_persistent_subagent_conversation_contract(
            &child,
            lineage.clone(),
            mez_agent::AllowedActionSet::say_only(),
            &parent,
            "Preserve original child history",
            mez_agent::SubagentScopeDeclaration {
                cooperation_mode: mez_agent::CooperationMode::OwnedWrite,
                approval_provenance: mez_agent::SubagentApprovalProvenance::Requested,
                current_directory: root.to_str().unwrap().into(),
                read_scopes: vec![root.to_str().unwrap().into()],
                write_scopes: vec![root.to_str().unwrap().into()],
                permission_preset: Some(mez_agent::PermissionPreset::Auto),
            },
        )
        .unwrap();
    let child_row = TranscriptEntry {
        conversation_id: child.clone(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "original-child-turn".into(),
        agent_id: format!("agent-{child_pane}"),
        pane_id: child_pane.to_string(),
        content: "original child history".into(),
    };
    store.append(&child_row).unwrap();
    store.save_agent_session_metadata(&id, &records).unwrap();
    let child_archive = store.transcript_path(&child).unwrap();
    let original_child = fs::read(&child_archive).unwrap();
    let checkpoint = store.agent_session_metadata_checkpoint_file(&id);
    let original_checkpoint = fs::read(&checkpoint).unwrap();

    let mut restarted = RuntimeServiceFixture::new().build_with_session(source.session().clone());
    restarted.set_agent_transcript_store(store.clone());
    assert_eq!(
        restarted
            .restore_agent_sessions_for_initial_startup(None, Default::default())
            .unwrap(),
        0
    );

    for (pane, cid) in [("%1", &parent), (child_pane.as_str(), &child)] {
        assert!(
            restarted
                .agent_shell_store()
                .get(pane)
                .is_none_or(|session| &session.session_id != cid)
        );
        assert!(store.startup_refusal_is_retained(cid).unwrap());
    }
    assert!(
        restarted
            .persistent_subagent(&format!("agent-{child_pane}"))
            .is_none()
    );
    assert!(restarted.pending_agent_provider_tasks().is_empty());
    assert_eq!(fs::read(child_archive).unwrap(), original_child);
    assert_eq!(
        store.conversation_subagent_lineage(&child).unwrap(),
        Some(lineage)
    );
    assert_eq!(
        store
            .persistent_subagent_parent_conversation(&child)
            .unwrap()
            .as_deref(),
        Some(parent.as_str())
    );
    assert!(
        fs::read_dir(checkpoint.parent().unwrap())
            .unwrap()
            .any(|entry| {
                let entry = entry.unwrap();
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("startup-refusal-")
                    && fs::read(entry.path()).unwrap() == original_checkpoint
            })
    );
    fs::remove_dir_all(root).unwrap();
}

/// A torn presentation batch is local to its saved conversation, even when
/// the old runtime and its in-memory write evidence are gone.
#[test]
fn runtime_initial_startup_isolates_torn_presentation_and_restores_sibling() {
    let root = temp_root("startup-torn-presentation");
    let store = AgentTranscriptStore::new(root.clone());
    let mut source = test_runtime_service();
    source.set_agent_transcript_store(store.clone());
    let primary = source
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let sibling_pane = source
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    let mut conversations = Vec::new();
    for (pane, text) in [
        ("%1", "TORN-PRESENTATION-PREFIX"),
        (sibling_pane.as_str(), "HEALTHY-PRESENTATION"),
    ] {
        let conversation = source
            .agent_shell_store_mut()
            .enter_or_resume(pane)
            .unwrap()
            .session_id
            .clone();
        source
            .append_agent_assistant_text_to_terminal_buffer(pane, text)
            .unwrap();
        conversations.push(conversation);
    }
    let [torn, healthy] = <[String; 2]>::try_from(conversations).unwrap();
    source.checkpoint_agent_session_metadata().unwrap();
    let session = source.session().clone();
    let checkpoint = store.agent_session_metadata_checkpoint_file(session.id.as_str());
    let original_checkpoint = fs::read(&checkpoint).unwrap();
    let path = store.presentation_path(&torn).unwrap();
    let index = path.with_file_name("presentation-index.tsv");
    let index_before = fs::read(&index).unwrap();
    let mut batch = store.inspect_presentation(&torn).unwrap();
    batch.push(batch[0].clone());
    store.tear_next_presentation_batch_for_tests();
    assert!(store.append_presentation_many_observed(&batch).is_err());
    let torn_bytes = fs::read(&path).unwrap();
    assert!(!torn_bytes.ends_with(b"\n"));
    drop(source);
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    let mut restarted = RuntimeServiceFixture::new().build_with_session(session);
    restarted.set_agent_transcript_store(reopened.clone());
    let restored = restarted.restore_agent_sessions_for_initial_startup(None, Default::default());
    let torn_binding = restarted
        .agent_shell_store()
        .get("%1")
        .map(|row| row.session_id.clone());
    let healthy_binding = restarted
        .agent_shell_store()
        .get(sibling_pane.as_str())
        .map(|row| row.session_id.clone());
    let healthy_screen = restarted
        .agent_pane_screen(sibling_pane.as_str())
        .map(|screen| screen.normal_content_lines().join("\n"));
    let refused = reopened.startup_refusal_is_retained(&torn).unwrap();
    let protected_checkpoint = fs::read_dir(checkpoint.parent().unwrap())
        .unwrap()
        .any(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("startup-refusal-")
                && fs::read(entry.path()).unwrap() == original_checkpoint
        });
    let no_provider_work = restarted.pending_agent_provider_tasks().is_empty();
    let payload_unchanged = fs::read(&path).unwrap() == torn_bytes;
    let index_unchanged = fs::read(index).unwrap() == index_before;
    drop(restarted);
    drop(reopened);
    fs::remove_dir_all(root).unwrap();

    assert_eq!(restored.unwrap(), 1);
    assert_ne!(torn_binding.as_deref(), Some(torn.as_str()));
    assert_eq!(healthy_binding.as_deref(), Some(healthy.as_str()));
    assert_eq!(
        healthy_screen
            .unwrap()
            .matches("HEALTHY-PRESENTATION")
            .count(),
        1
    );
    assert!(refused && protected_checkpoint);
    assert!(payload_unchanged && index_unchanged && no_provider_work);
}

/// A retained accepted receipt whose raw source conflicts must not kill daemon
/// startup. Before normal checkpoints can omit that binding, its exact original
/// file is backed up durably. Repeated launches retain the receipt and source.
#[test]
fn runtime_startup_isolates_conflicting_receipt_and_preserves_original_checkpoint() {
    let mut store = AgentTranscriptStore::new(temp_root("startup-transcript-refusal"));
    store
        .set_saved_session_retention_policy(
            crate::storage::transcript::SavedSessionRetentionPolicy {
                retention_days: 1,
                max_active_sessions: 1,
            },
        )
        .unwrap();
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let row = TranscriptEntry {
        conversation_id: conversation.clone(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "original-turn".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "accepted source".into(),
    };
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();
    let checkpoint = store.agent_session_metadata_checkpoint_file(service.session.id.as_str());
    let original_checkpoint = fs::read(&checkpoint).unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    let mut changed = row;
    changed.content = "conflicting source".into();
    store.append(&changed).unwrap();
    let raw = fs::read(store.transcript_path(&conversation).unwrap()).unwrap();
    for _ in 0..2 {
        let mut restarted = test_runtime_service();
        restarted.session.id = service.session.id.clone();
        restarted.set_agent_transcript_store(store.clone());
        // Later launches may restore an independent display session allocated
        // by the earlier refusal notice; the failed binding must never return.
        restarted
            .restore_agent_sessions_from_transcript_store()
            .unwrap();
        assert!(
            restarted
                .agent_shell_store()
                .get("%1")
                .is_none_or(|session| session.session_id != conversation)
        );
        assert!(store.has_unsettled_append_receipts(&conversation).unwrap());
        assert_eq!(
            fs::read(store.transcript_path(&conversation).unwrap()).unwrap(),
            raw
        );
        restarted.checkpoint_agent_session_metadata().unwrap();
        let backups = fs::read_dir(checkpoint.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("startup-refusal-")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), original_checkpoint);
        assert!(
            store
                .lock_resume_replay_snapshot(&conversation, true)
                .is_err()
        );
        let retention = store
            .enforce_saved_session_retention(i64::MAX as u64, &Default::default())
            .unwrap();
        // Status rendering can allocate an unrelated empty display session.
        // Only the refused source is held by this recovery contract.
        assert!(!retention.deleted_conversation_ids.contains(&conversation));
        assert!(retention.failures.is_empty(), "{retention:?}");
        assert_eq!(
            fs::read(store.transcript_path(&conversation).unwrap()).unwrap(),
            raw
        );
    }
    fs::remove_dir_all(store.root()).unwrap();
}
