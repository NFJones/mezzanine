//! Checked chronology candidate acceptance across conversation replacement.
//!
//! Accepted interruption history belongs to the original conversation, not the
//! current pane binding. These tests keep append admission separate from disk I/O.

use super::*;

mod receive_admission;
mod snapshot_handoff;

/// A cancelled prompt that never reached a worker releases its preparation
/// slot at Stop, before any drain and while original bookkeeping is held.
#[test]
fn runtime_cancelled_queued_prompt_releases_slot_before_bookkeeping_settles() {
    let (mut service, store, conversation) = stopped_candidate_fixture("queued-prompt-stop");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        service.use_agent_source_preparation_adapter();
        let reserved = (0..7)
            .map(|_| service.reserve_agent_source_preparation().unwrap())
            .collect::<Vec<_>>();
        let primary = service
            .attach_primary("queued-prompt-stop", true, Size::new(80, 24).unwrap(), 121)
            .unwrap();
        let original = service.claim_bookkeeping_candidates().pop().unwrap();
        let turns = service.agent_turn_ledger().turns().len();
        assert!(service.persistence.bookkeeping_pending(&conversation));
        service
            .begin_agent_prompt_history_preparation(primary.clone(), "%1", "held prompt")
            .unwrap();
        assert!(service.take_pending_agent_history_preparations().is_empty());
        assert!(service.agent_command_is_active("%1"));
        assert!(service.reserve_agent_source_preparation().is_err());

        let stopped = service
            .execute_agent_shell_command(&primary, "/stop")
            .unwrap();
        assert!(stopped.contains("command_cancelled=true"), "{stopped}");
        assert!(!service.agent_command_is_active("%1"));
        assert!(
            service.reserve_agent_source_preparation().is_ok(),
            "Stop must return the unissued slot without a history drain"
        );
        assert!(service.take_pending_agent_history_preparations().is_empty());
        assert!(service.persistence.bookkeeping_pending(&conversation));
        assert!(service.claim_bookkeeping_candidates().is_empty());
        assert_eq!(
            service
                .persistence
                .bookkeeping_candidate_conversation(original.candidate.generation),
            Some(conversation.as_str())
        );
        assert_eq!(service.agent_turn_ledger().turns().len(), turns);
        assert!(service.pending_agent_provider_tasks().is_empty());
        drop(reserved);
    }));
    let retirement = service.terminate_all_pane_processes();
    let cleanup = fs::remove_dir_all(store.root());
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    retirement.unwrap();
    cleanup.unwrap();
}

/// Late original bookkeeping must fence a prepared prompt even when the
/// conversation binding and its transcript counters have not changed.
#[test]
fn runtime_deferred_prompt_refuses_late_bookkeeping_at_adoption() {
    let (mut service, store, conversation) = stopped_candidate_fixture("late-prompt");
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    let candidate = service
        .persistence
        .take_bookkeeping_candidate(work.candidate.generation)
        .unwrap();
    seed_compaction_prefix(&mut service, &store, &conversation);
    let primary = service
        .attach_primary("late-prompt", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    service
        .begin_agent_prompt_history_preparation(primary, "%1", "prompt over checked history")
        .unwrap();
    let dispatch = service
        .take_pending_agent_prompt_history_for_tests()
        .pop()
        .unwrap();
    assert!(service.claim_agent_prompt_history_preparation(&dispatch));
    let history = crate::runtime::control::execute_runtime_agent_prompt_history_work(
        dispatch.history_work.clone(),
    )
    .unwrap();
    let turns = service.agent_turn_ledger().turns().len();
    service.persistence.queue_bookkeeping_candidate(candidate);
    let result = service.complete_agent_prompt_history_preparation(&dispatch, Ok(history));
    let turn_count = service.agent_turn_ledger().turns().len();
    let active = service.agent_command_is_active("%1");
    let still_pending = service.persistence.bookkeeping_pending(&conversation);
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(store.root()).unwrap();
    let error = result.expect_err("the shorter history cannot start a turn");
    assert!(
        error.message().contains("bookkeeping must settle"),
        "{error}"
    );
    assert_eq!(turn_count, turns);
    assert!(!active);
    assert!(still_pending, "the original candidate must remain owned");
}

/// A genuine retained stopped-turn candidate is not a durable archive suffix.
/// Saved fork must settle its failed command without consuming or bypassing
/// queued, claimed, or failed/blocked bookkeeping work. The source archive stays
/// byte-identical and no target appears from the shorter materialized prefix.
#[test]
fn runtime_saved_fork_preserves_bookkeeping_candidate_admission_fence() {
    for state in ["queued", "claimed", "blocked"] {
        let (mut service, store, conversation) = stopped_candidate_fixture(state);
        seed_compaction_prefix(&mut service, &store, &conversation);
        if state != "queued" {
            let work = service.claim_bookkeeping_candidates().pop().unwrap();
            if state == "blocked" {
                assert!(
                    service
                        .complete_bookkeeping_candidate(
                            work,
                            Err(MezError::invalid_state("owned source check failure"))
                        )
                        .is_err()
                );
            }
        }
        let path = store.transcript_path(&conversation).unwrap();
        let before = std::fs::read(&path).unwrap();
        let primary = service
            .attach_primary("saved-fork-fence", true, Size::new(80, 24).unwrap(), 121)
            .unwrap();
        let response = service
            .execute_agent_shell_command(&primary, "/fork bookkeeping-fork-target")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response).unwrap()["body"],
            serde_json::Value::Null
        );
        assert!(service.agent_command_is_active("%1"), "{state}");
        assert!(
            service
                .run_pending_deferred_agent_command_for_tests()
                .unwrap()
                .is_none()
        );
        assert_eq!(
            service.agent_command_lifecycle_phase_for_tests("%1"),
            Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Failed)
        );
        assert!(service.persistence.bookkeeping_pending(&conversation));
        assert!(
            store
                .saved_session("bookkeeping-fork-target")
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "{state}");
        service.terminate_all_pane_processes().unwrap();
    }
}

/// Real stopped-turn chronology candidates must fence manual compaction even
/// when earlier eligible durable rows exist. Queued, worker-claimed and blocked
/// candidates are all unchecked history; asynchronous admission must not mark
/// compacting or queue a provider from a partial conversation.
#[test]
fn runtime_manual_compaction_preparation_preserves_bookkeeping_admission_fence() {
    for state in ["queued", "claimed", "blocked"] {
        let (mut service, store, conversation) = stopped_candidate_fixture(state);
        seed_compaction_prefix(&mut service, &store, &conversation);
        if state != "queued" {
            let work = service.claim_bookkeeping_candidates().pop().unwrap();
            if state == "blocked" {
                assert!(
                    service
                        .complete_bookkeeping_candidate(
                            work,
                            Err(MezError::invalid_state("fixture archive check failed"))
                        )
                        .is_err()
                );
            }
        }
        service.use_agent_source_preparation_adapter();
        let primary = service
            .attach_primary("fence-test", true, Size::new(80, 24).unwrap(), 121)
            .unwrap();
        let response = service
            .execute_agent_shell_command(&primary, "/compact")
            .unwrap();
        assert!(response.contains("bookkeeping must settle"), "{response}");
        assert!(!service.agent_is_compacting("%1"));
        assert!(service.take_manual_compaction_preparations().is_empty());
        assert!(service.pending_agent_compaction_task_ids().is_empty());
        assert!(store.compaction_epoch(&conversation).unwrap().is_none());
        service.terminate_all_pane_processes().unwrap();
    }
}

/// A candidate arriving while source work is owned must also fence adoption.
/// The fixture temporarily retains a genuine stopped-turn candidate outside the
/// persistence queue solely to place its arrival between admission and callback.
/// No unchecked history may reach the existing compactor after that arrival.
#[test]
fn runtime_manual_compaction_preparation_rechecks_bookkeeping_at_adoption() {
    let (mut service, store, conversation) = stopped_candidate_fixture("late-compact");
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    let candidate = service
        .persistence
        .take_bookkeeping_candidate(work.candidate.generation)
        .unwrap();
    seed_compaction_prefix(&mut service, &store, &conversation);
    service.use_agent_source_preparation_adapter();
    let primary = service
        .attach_primary("late-fence-test", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    let response = service
        .execute_agent_shell_command(&primary, "/compact")
        .unwrap();
    assert!(response.contains("state=preparing"), "{response}");
    let preparation = service.take_manual_compaction_preparations().pop().unwrap();
    let source = preparation.execute_source();
    service.persistence.queue_bookkeeping_candidate(candidate);
    let error = service
        .complete_manual_compaction_preparation(&preparation, source)
        .unwrap_err();
    assert!(error.message().contains("bookkeeping must settle"));
    assert!(!service.agent_is_compacting("%1"));
    assert!(service.pending_agent_compaction_task_ids().is_empty());
    assert!(store.compaction_epoch(&conversation).unwrap().is_none());
    service.terminate_all_pane_processes().unwrap();
}

/// A genuine candidate may arrive after the loop worker captured history while
/// the binding counters remain unchanged. Both the original parent and a
/// count-only NoStore source must still fence adoption in every loop mode.
/// Queued, claimed and blocked candidates remain owned; no target or provider
/// turn may be created from the earlier shorter projection.
#[test]
fn runtime_loop_source_preparation_rechecks_late_bookkeeping_at_adoption() {
    for no_store in [false, true] {
        for mode in ["", "--fork", "--new"] {
            for phase in ["queued", "claimed", "blocked"] {
                let (mut service, store, conversation) = stopped_candidate_fixture("late-loop");
                let candidate_work = service.claim_bookkeeping_candidates().pop().unwrap();
                let candidate = service
                    .persistence
                    .take_bookkeeping_candidate(candidate_work.candidate.generation)
                    .unwrap();
                seed_compaction_prefix(&mut service, &store, &conversation);
                if no_store {
                    service
                        .agent_shell_store_mut()
                        .bind_ephemeral_conversation_with_lineage_and_transcript_source(
                            "%1",
                            "original-unsaved-loop-parent",
                            0,
                            None,
                            Some(conversation.clone()),
                            3,
                        )
                        .unwrap();
                }
                let before = service
                    .agent_shell_store()
                    .get("%1")
                    .unwrap()
                    .session_id
                    .clone();
                let turns = service.agent_turn_ledger().turns().len();
                service.use_agent_source_preparation_adapter();
                let primary = service
                    .attach_primary("late-loop-fence", true, Size::new(80, 24).unwrap(), 121)
                    .unwrap();
                service
                    .execute_agent_shell_command(
                        &primary,
                        &format!("/loop {mode} inspect original history"),
                    )
                    .unwrap();
                let dispatch = service
                    .take_pending_deferred_agent_commands()
                    .pop()
                    .unwrap();
                let work = service
                    .claim_agent_command_work(
                        &dispatch.primary_client_id,
                        &dispatch.pane_id,
                        &dispatch.command,
                        &dispatch.input,
                        dispatch.claim_generation,
                        &dispatch.conversation_id,
                    )
                    .unwrap()
                    .unwrap();
                let result = RuntimeSessionService::execute_deferred_agent_command(&work);
                assert!(
                    matches!(
                        result,
                        crate::runtime::RuntimeAgentCommandAsyncOutcome::LoopSource(_)
                    ),
                    "{result:?}"
                );
                service.persistence.queue_bookkeeping_candidate(candidate);
                if phase != "queued" {
                    let candidate_work = service.claim_bookkeeping_candidates().pop().unwrap();
                    if phase == "blocked" {
                        assert!(
                            service
                                .complete_bookkeeping_candidate(
                                    candidate_work,
                                    Err(MezError::invalid_state("original candidate blocked"))
                                )
                                .is_err()
                        );
                    }
                }
                assert!(service.complete_agent_command_work(&work, result).unwrap());
                assert!(service.persistence.bookkeeping_pending(&conversation));
                assert!(
                    service.agent_loop_state("%1").is_none(),
                    "no_store={no_store} mode={mode} phase={phase}"
                );
                assert_eq!(
                    service.agent_shell_store().get("%1").unwrap().session_id,
                    before
                );
                assert_eq!(service.agent_turn_ledger().turns().len(), turns);
                assert_eq!(
                    service.agent_command_lifecycle_phase_for_tests("%1"),
                    Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Failed)
                );
                service.terminate_all_pane_processes().unwrap();
            }
        }
    }
}

/// Unchecked chronology arriving after context capture must still fence the
/// final rendered request. This places a genuine retained candidate between
/// the two worker callbacks and verifies no model task or epoch is adopted.
#[test]
fn runtime_manual_compaction_request_rechecks_late_bookkeeping() {
    let (mut service, store, conversation) = stopped_candidate_fixture("late-request");
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    let candidate = service
        .persistence
        .take_bookkeeping_candidate(work.candidate.generation)
        .unwrap();
    service.replace_config_layers(vec![ConfigLayer {name:"late-request-bookkeeping".into(),path:None,format:ConfigFormat::Toml,scope:ConfigScope::Primary,trusted:true,
        text:"[agents]\ndefault_provider=\"openai\"\ndefault_model_profile=\"default\"\n[providers.openai]\nkind=\"openai\"\nmodels=[\"fixture-model\"]\ndefault_model=\"fixture-model\"\n[model_profiles.default]\nprovider=\"openai\"\nmodel=\"fixture-model\"\ncontext_window_tokens=128000\n".into()}]).unwrap();
    seed_compaction_prefix(&mut service, &store, &conversation);
    service.use_agent_source_preparation_adapter();
    let primary = service
        .attach_primary("late-request", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    assert!(
        service
            .execute_agent_shell_command(&primary, "/compact")
            .unwrap()
            .contains("state=preparing")
    );
    let source = service.take_manual_compaction_preparations().pop().unwrap();
    let rows = source.execute_source();
    assert!(
        service
            .complete_manual_compaction_preparation(&source, rows)
            .unwrap()
    );
    let request = service.take_manual_compaction_requests().pop().unwrap();
    let rendered = request.execute_request();
    service.persistence.queue_bookkeeping_candidate(candidate);
    let error = service
        .complete_manual_compaction_request(&request, rendered)
        .unwrap_err();
    assert!(error.message().contains("bookkeeping must settle"));
    assert!(!service.agent_is_compacting("%1"));
    assert!(service.pending_agent_compaction_task_ids().is_empty());
    assert!(store.compaction_epoch(&conversation).unwrap().is_none());
    service.terminate_all_pane_processes().unwrap();
}

/// Adds an independently eligible durable prefix while preserving the original
/// conversation whose terminal bookkeeping is being qualified by these tests.
fn seed_compaction_prefix(
    service: &mut RuntimeSessionService,
    store: &AgentTranscriptStore,
    conversation: &str,
) {
    for sequence in 1..=3 {
        store
            .append(&TranscriptEntry {
                conversation_id: conversation.into(),
                sequence,
                created_at_unix_seconds: sequence,
                role: TranscriptRole::User,
                turn_id: format!("prefix-{sequence}"),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: format!(
                    "literal historical prefix {sequence} {}",
                    "source ".repeat(5_000)
                ),
            })
            .unwrap();
    }
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", conversation, 3)
        .unwrap();
}

/// Replacing a stopped conversation while its checked read is outstanding must
/// preserve the original interruption rows without updating replacement counters.
#[test]
fn runtime_bookkeeping_candidate_survives_conversation_replacement() {
    let store = AgentTranscriptStore::new(temp_root("bookkeeping-replacement"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    service.persistence.enable_transcript_adapter();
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
    service
        .start_agent_prompt_turn("%1", "retain the original interrupted prompt")
        .unwrap();
    service.stop_agent_turn_for_pane("%1").unwrap();
    let original = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    let history = work.execute();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"replace","method":"agent/shell/command","params":{"idempotency_key":"replace","input":"/new"}}"#,
        &primary,
    );
    assert!(response.contains("new=true"), "{response}");
    let replacement = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert_ne!(replacement, original);
    assert!(
        service
            .complete_bookkeeping_candidate(work, history)
            .unwrap(),
        "accepted chronology must survive replacement"
    );
    let effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let rows = effects
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } => {
                Some(entries.entries().to_vec())
            }
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row.conversation_id == original));
    assert!(rows.iter().any(|row| {
        row.content
            .contains("retain the original interrupted prompt")
    }));
    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .transcript_entries,
        0
    );
    store.append_many(&rows).unwrap();
    assert_eq!(store.inspect(&original).unwrap(), rows);
    service.terminate_all_pane_processes().unwrap();
}

/// Removing the original pane binding must not discard accepted interruption
/// history or recreate a live session while admitting its durable append.
#[test]
fn runtime_bookkeeping_candidate_survives_removed_session() {
    let (mut service, store, conversation) = stopped_candidate_fixture("removed");
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    service.agent_shell_store_mut().remove_session("%1");
    let history = work.execute();
    assert!(
        service
            .complete_bookkeeping_candidate(work, history)
            .unwrap()
    );
    assert!(service.agent_shell_store().get("%1").is_none());
    let rows = candidate_rows(&mut service);
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row.conversation_id == conversation));
    store.append_many(&rows).unwrap();
    assert_eq!(store.inspect(&conversation).unwrap(), rows);
    service.terminate_all_pane_processes().unwrap();
}

/// Failed archive checks retain the accepted candidate and fence history;
/// duplicate completion cannot replace the failure with invented empty history.
#[test]
fn runtime_bookkeeping_candidate_failed_read_stays_fenced() {
    let (mut service, _, conversation) = stopped_candidate_fixture("failed-read");
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    let duplicate = work.clone();
    assert!(
        service
            .complete_bookkeeping_candidate(
                work,
                Err(MezError::invalid_state("required archive missing"))
            )
            .is_err()
    );
    assert!(service.persistence.bookkeeping_pending(&conversation));
    assert!(service.claim_bookkeeping_candidates().is_empty());
    assert!(
        !service
            .complete_bookkeeping_candidate(duplicate, Ok((Vec::new(), 1)))
            .unwrap()
    );
    assert!(service.start_agent_prompt_turn("%1", "continue").is_err());
    assert!(service.prepare_subagent_fork_read_work("agent-%1").is_err());
    assert!(candidate_rows(&mut service).is_empty());
    service.terminate_all_pane_processes().unwrap();
}

/// Only the oldest candidate for a conversation can be claimed. The next
/// candidate sees accepted pending rows and deduplicates exact repeated history.
#[test]
fn runtime_bookkeeping_candidates_accept_in_order_without_duplicates() {
    let (mut service, store, conversation) = stopped_candidate_fixture("ordered");
    let work = service.claim_bookkeeping_candidates().pop().unwrap();
    service
        .persistence
        .queue_bookkeeping_candidate(work.candidate.clone());
    assert!(service.claim_bookkeeping_candidates().is_empty());
    let history = work.execute();
    assert!(
        service
            .complete_bookkeeping_candidate(work.clone(), history)
            .unwrap()
    );
    assert!(
        !service
            .complete_bookkeeping_candidate(work, Ok((Vec::new(), 1)))
            .unwrap()
    );
    let next = service.claim_bookkeeping_candidates().pop().unwrap();
    let history = next.execute();
    assert!(
        service
            .complete_bookkeeping_candidate(next, history)
            .unwrap()
    );
    assert!(!service.persistence.bookkeeping_pending(&conversation));
    let rows = candidate_rows(&mut service);
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(
                mez_agent::TranscriptContextEvent::from_transcript_content(&row.content),
                Some(mez_agent::TranscriptContextEvent::InterruptedTurn { .. })
            ))
            .count(),
        1
    );
    store.append_many(&rows).unwrap();
    assert_eq!(store.inspect(&conversation).unwrap(), rows);
    service.terminate_all_pane_processes().unwrap();
}

/// Creates an adapter-owned stopped turn with one unchecked interruption candidate.
fn stopped_candidate_fixture(label: &str) -> (RuntimeSessionService, AgentTranscriptStore, String) {
    let store = AgentTranscriptStore::new(temp_root(&format!("bookkeeping-{label}")));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    service.persistence.enable_transcript_adapter();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .start_agent_prompt_turn("%1", "retained candidate prompt")
        .unwrap();
    service.stop_agent_turn_for_pane("%1").unwrap();
    (service, store, conversation)
}

/// Returns accepted append rows, excluding presentation and metadata effects.
fn candidate_rows(service: &mut RuntimeSessionService) -> Vec<TranscriptEntry> {
    service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } => {
                Some(entries.entries().to_vec())
            }
            _ => None,
        })
        .flatten()
        .collect()
}
