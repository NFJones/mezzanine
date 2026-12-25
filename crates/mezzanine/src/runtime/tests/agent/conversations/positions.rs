//! Resume and daemon restore preserve independent archive and replay positions.
//!
//! These acceptance tests use real saved archives and command adoption rather
//! than normalizing counters in a fixture. Repeated boundaries must derive raw
//! counts from physical rows and authoritative prefix coverage, independently of
//! selective model projection and any new diagnostic rows written on restart.

use super::fork_fixtures::{CONVERSATION, resumed_source};
use super::*;

/// Checks both domains against current durable evidence, then verifies that
/// context projection and an actual fork-source read agree with those domains.
fn assert_position(service: &mut RuntimeSessionService, store: &AgentTranscriptStore, prefix: u64) {
    let high = store.inspect(CONVERSATION).unwrap().len() as u64;
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(session.session_id, CONVERSATION);
    assert_eq!(session.transcript_high_water, high);
    // The original legacy prefix cut can become a typed archive cut through all
    // migrated rows. Exact retained members still replay from immutable backing;
    // their cardinality is independent of later physical post-cut rows.
    let position = store
        .lock_resume_replay_snapshot(CONVERSATION, true)
        .unwrap()
        .position;
    assert_eq!(position.logical_high_water, high);
    assert_eq!(session.transcript_entries, position.active_raw_entries);
    let context = service
        .agent_context_for_pane_prompt("%1", "continue", 0)
        .unwrap();
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| block.content == "FROZEN_PREFIX")
            .count(),
        1
    );
    assert!(
        !context
            .blocks()
            .iter()
            .any(|block| block.content == "raw source 1")
    );
    let snapshot = service
        .prepare_subagent_fork_read_work("agent-%1")
        .unwrap()
        .unwrap()
        .execute()
        .unwrap();
    assert_eq!(snapshot.source_high_water, high);
    assert_eq!(snapshot.entries.len() as u64, high - prefix);
    assert!(snapshot.compaction_epoch.is_none());
}

/// Repeated real resume and daemon checkpoint/restore retain the same position
/// semantics for a retained suffix and a fully compacted archive. Prefix
/// normalization selects one head; restart diagnostics may extend both domains
/// but cannot resurrect its covered source.
#[test]
fn runtime_conversation_positions_survive_repeated_resume_and_daemon_restore() {
    for prefix in [1, 5] {
        let (mut service, store, primary) = resumed_source(5, prefix);
        for _ in 0..2 {
            assert_position(&mut service, &store, prefix);
            service
                .execute_agent_shell_command(&primary, "/new")
                .unwrap();
            let response = service
                .execute_agent_shell_command(&primary, &format!("/resume {CONVERSATION}"))
                .unwrap();
            let settled = service
                .run_pending_deferred_agent_command_for_tests()
                .unwrap()
                .unwrap_or(response);
            assert!(settled.contains("resumed=true"), "{settled}");
        }
        assert_position(&mut service, &store, prefix);
        service.checkpoint_agent_session_metadata().unwrap();
        let mut restarted = test_runtime_service();
        restarted.session.id = service.session().id.clone();
        restarted.set_agent_transcript_store(AgentTranscriptStore::new(store.root().to_path_buf()));
        assert_eq!(
            restarted
                .restore_agent_sessions_from_transcript_store()
                .unwrap(),
            1
        );
        assert_position(&mut restarted, &store, prefix);
    }
}

/// A corrupt target fails through real resume preparation without replacing the
/// current compacted conversation or either of its counters. Its valid context
/// and source remain usable after the failed command; no provider is involved.
#[test]
fn runtime_conversation_positions_survive_failed_resume_to_corrupt_target() {
    let (mut service, store, primary) = resumed_source(5, 1);
    let before = service.agent_shell_store().get("%1").unwrap().clone();
    let target = "018f6b3a-1b2c-7000-9000-cafebabe0022";
    let mut entry = super::fork_fixtures::row(1);
    entry.conversation_id = target.into();
    store.append(&entry).unwrap();
    let path = store.transcript_path(target).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{corrupt target}\n");
    std::fs::write(path, bytes).unwrap();
    let result = service
        .execute_agent_shell_command(&primary, &format!("/resume {target}"))
        .and_then(|response| {
            service
                .run_pending_deferred_agent_command_for_tests()
                .map(|outcome| outcome.unwrap_or(response))
        });
    let response: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
    assert_eq!(response["kind"], "display");
    assert!(
        response["body"]
            .as_str()
            .unwrap()
            .contains("agent command error: invalid transcript entry"),
        "corrupt target must report its actual preparation failure: {response}"
    );
    assert!(response["turn"].is_null());
    let after = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(after.session_id, before.session_id);
    assert_eq!(after.transcript_entries, before.transcript_entries);
    assert_eq!(after.transcript_high_water, before.transcript_high_water);
    assert_position(&mut service, &store, 1);
}

/// Complete a row-only repair outside a real typed cut, then remove only the
/// required image. Cold startup and deferred resume must refuse without an
/// outstanding receipt; restoring the original image permits pane adoption.
#[test]
fn runtime_resume_requires_verified_post_cut_image_after_receipt_retirement() {
    use mez_agent::transcript::{TranscriptContextEvent, TranscriptContextRecord};

    let (mut source, store, _) = resumed_source(5, 1);
    assert_position(&mut source, &store, 1);
    let (_, mut replay) = store
        .load_replay_epoch(CONVERSATION, mez_agent::AgentContext::empty())
        .unwrap()
        .unwrap();
    replay
        .append_fact("arrival", "verified original tail")
        .unwrap();
    let event = replay.context().chronology().last().unwrap();
    let mut row = super::fork_fixtures::row(6);
    row.role = TranscriptRole::System;
    row.content = TranscriptContextRecord::new(
        TranscriptContextEvent::prompt_boundary_with_event_sequence(
            event.block().source,
            event.sequence().get(),
            &event.block().label,
            &event.block().content,
        )
        .unwrap(),
        event.record(),
        None,
    )
    .unwrap()
    .to_transcript_content()
    .unwrap();
    let owner = source.session().id.to_string();
    drop(source);
    let mut records = store.load_agent_session_metadata(&owner).unwrap();
    assert_eq!(records[0].conversation_id, CONVERSATION);
    records[0].transcript_entries = 6;
    store.save_agent_session_metadata(&owner, &records).unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&row), 9)
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(&owner, &records, &[CONVERSATION].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation(&owner, CONVERSATION, digest)
            .unwrap(),
        6
    );
    assert!(!store.has_unsettled_append_receipts(CONVERSATION).unwrap());

    let db_path = store.root().join(CONVERSATION).join("row-origins.sqlite3");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    let image: (String, String) = db
        .query_row(
            "SELECT origin, digest FROM row_digests WHERE sequence='6'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        db.execute("DELETE FROM row_digests WHERE sequence='6'", [])
            .unwrap(),
        1
    );
    drop(db);
    let cold = AgentTranscriptStore::new(store.root());
    let failures = cold
        .recover_scoped_append_receipts_for_startup(
            &owner,
            &[(CONVERSATION, 6)].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    assert!(
        failures[CONVERSATION]
            .to_string()
            .contains("required verified startup tail image is missing")
    );
    let mut destination = test_runtime_service();
    destination.session.id = mez_core::StableId::new('$', 2);
    destination.set_agent_transcript_store(cold);
    let primary = destination
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let before = destination
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let resume = |destination: &mut RuntimeSessionService| {
        let response = destination
            .execute_agent_shell_command(&primary, &format!("/resume {CONVERSATION}"))
            .unwrap();
        destination
            .run_pending_deferred_agent_command_for_tests()
            .unwrap()
            .unwrap_or(response)
    };
    let refused = resume(&mut destination);
    assert!(
        refused.contains("required verified startup tail image is missing"),
        "{refused}"
    );
    assert_eq!(
        destination
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id,
        before
    );

    let db = rusqlite::Connection::open(db_path).unwrap();
    db.execute(
        "INSERT INTO row_digests VALUES ('6', ?1, ?2)",
        [&image.0, &image.1],
    )
    .unwrap();
    drop(db);
    let resumed = resume(&mut destination);
    assert!(resumed.contains("resumed=true"), "{resumed}");
    assert_eq!(
        destination
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id,
        CONVERSATION
    );
    assert!(destination.pending_agent_provider_tasks().is_empty());
    drop(destination);
    std::fs::remove_dir_all(store.root()).unwrap();
}
