//! Stop/continue persistence must retain each original occurrence exactly once.

use super::*;
use mez_agent::transcript::TranscriptContextRecord;

/// Runs original checked candidates, real append batches and their completion
/// events. Display effects keep their existing owner and are irrelevant here.
fn admit_bookkeeping(service: &mut RuntimeSessionService) {
    for work in service.claim_bookkeeping_candidates() {
        let history = work.execute();
        assert!(
            service
                .complete_bookkeeping_candidate(work, history)
                .unwrap()
        );
    }
}

fn settle_appends(service: &mut RuntimeSessionService) {
    for effect in service
        .drain_transcript_persistence_transition()
        .side_effects
    {
        match effect {
            RuntimeSideEffect::PersistTranscriptEntries { store, batch, path } => {
                let bytes = store
                    .commit_accounted_transcript_batch(&batch, batch.first_sequence())
                    .unwrap_or_else(|error| panic!("append {}..{}: {error}; rows={:?}", batch.first_sequence(), batch.entries().last().unwrap().sequence, batch.entries().iter().map(|row| (row.sequence, &row.turn_id, mez_agent::transcript::TranscriptContextRecord::from_transcript_content(&row.content).ok().flatten().map(|record| record.record().occurrence_id()))).collect::<Vec<_>>()));
                service
                    .apply_persistence_transition(
                        crate::runtime::PersistenceEvent::TranscriptCompleted {
                            conversation_id: batch.conversation_id().into(),
                            first_sequence: batch.first_sequence(),
                            batch,
                            path,
                            bytes,
                        },
                    )
                    .unwrap();
            }
            RuntimeSideEffect::PersistAgentSessionMetadata {
                store,
                mezzanine_session_id,
                records,
                ..
            } => {
                store
                    .save_agent_session_metadata_checkpoint(&mezzanine_session_id, &records)
                    .unwrap();
            }
            effect => service.queue_transcript_for_tests(effect),
        }
    }
}

/// A reused conversation with a real replay head must reopen after Stop and
/// a follow-up without changing either stored interruption reservation.
#[test]
fn runtime_stopped_reuse_loop_and_followup_reopen_from_stored_head() {
    use crate::test_support::replay_epoch::{CONVERSATION, Fixture};
    use mez_agent::TranscriptContextEvent;

    for deferred in [false, true] {
        let fixture = Fixture::new();
        let original_instruction = fixture
            .source
            .context()
            .chronology()
            .iter()
            .find(|event| event.sequence() == fixture.instruction)
            .unwrap()
            .record();
        let mut service = test_runtime_service();
        service.set_agent_transcript_store(fixture.store.clone());
        if deferred {
            service.persistence.enable_transcript_adapter();
        }
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service.session.set_pane_live_state("%1", false).unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service
            .agent_shell_store_mut()
            .bind_conversation("%1", CONVERSATION, 0)
            .unwrap();

        let reply = service
            .execute_agent_shell_command(&primary, "/loop --limit 3 inspect first")
            .unwrap();
        assert!(service.agent_loop_is_active("%1"), "{reply}");
        let first = service.agent_turn_ledger().turns().last().unwrap().clone();
        assert_eq!(first.conversation_id, CONVERSATION);
        assert!(
            service.agent_turn_contexts()[&first.turn_id]
                .chronology()
                .iter()
                .any(|event| event.record() == original_instruction
                    && event.sequence() == fixture.instruction)
        );
        service.stop_agent_turn_for_pane("%1").unwrap();
        assert!(!service.agent_loop_is_active("%1"));
        admit_bookkeeping(&mut service);
        settle_appends(&mut service);

        let followup = service
            .start_agent_prompt_turn("%1", "explicit follow-up")
            .unwrap();
        let live = service.agent_turn_contexts()[&followup.turn_id].chronology();
        let prompt = live.last().unwrap();
        assert_eq!(prompt.block().content, "explicit follow-up");
        let expected_prompt = (prompt.record(), prompt.sequence().get());
        let mut expected_history = live
            .iter()
            .map(|event| (event.record(), event.sequence().get()))
            .collect::<Vec<_>>();
        service.stop_agent_turn_for_pane("%1").unwrap();
        admit_bookkeeping(&mut service);
        settle_appends(&mut service);

        let rows = fixture.store.inspect(CONVERSATION).unwrap();
        let markers = rows
            .iter()
            .filter_map(|row| {
                let record =
                    TranscriptContextRecord::from_transcript_content(&row.content).unwrap()?;
                match record.event() {
                    TranscriptContextEvent::InterruptedTurn {
                        event_sequence: Some(sequence),
                        ..
                    } => Some((row.turn_id.as_str(), record.record(), *sequence)),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].0, first.turn_id);
        assert_eq!(markers[1].0, followup.turn_id);
        assert!(markers[0].2 < expected_prompt.1 && expected_prompt.1 < markers[1].2);
        for expected in [
            (original_instruction, fixture.instruction.get()),
            (markers[0].1, markers[0].2),
        ] {
            assert_eq!(
                expected_history
                    .iter()
                    .filter(|event| **event == expected)
                    .count(),
                1,
                "the live follow-up must retain each independently known event once"
            );
        }
        expected_history.push((markers[1].1, markers[1].2));
        service.terminate_all_pane_processes().unwrap();

        let mut reopened = test_runtime_service();
        reopened.set_agent_transcript_store(AgentTranscriptStore::new(fixture.store.root()));
        reopened
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        reopened
            .agent_shell_store_mut()
            .bind_conversation("%1", CONVERSATION, rows.last().unwrap().sequence)
            .unwrap();
        let next = reopened
            .start_agent_prompt_turn("%1", "another prompt")
            .unwrap();
        assert_eq!(
            reopened
                .agent_turn_ledger()
                .turn(&next.turn_id)
                .unwrap()
                .conversation_id,
            CONVERSATION
        );
        let context = &reopened.agent_turn_contexts()[&next.turn_id];
        context.validate_durable().unwrap();
        let (next_prompt, history) = context.chronology().split_last().unwrap();
        assert_eq!(
            history
                .iter()
                .map(|event| (event.record(), event.sequence().get()))
                .collect::<Vec<_>>(),
            expected_history,
        );
        assert_eq!(next_prompt.block().content, "another prompt");
        assert!(next_prompt.sequence().get() > markers[1].2);
        reopened.terminate_all_pane_processes().unwrap();
    }
}

/// Exercises actual stop, next-prompt admission, archive append and cold restore.
/// Both a stop before a response and a stop with grouped execution must persist
/// the new prompt, without reattributing old task roots or execution descriptors.
#[test]
fn runtime_interrupted_continuation_persists_each_occurrence_once_and_restarts() {
    for (deferred, with_execution) in [(false, false), (false, true), (true, false), (true, true)] {
        let store = AgentTranscriptStore::new(temp_root("continued-occurrence-persistence"));
        let mut service = test_runtime_service();
        service.set_agent_transcript_store(store.clone());
        if deferred {
            service.persistence.enable_transcript_adapter();
        }
        service
            .start_initial_pane_process(Some("cat >/dev/null"))
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let first = service
            .start_agent_prompt_turn("%1", "original prompt")
            .unwrap();
        let conversation = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        if with_execution {
            // Runtime hints are intentionally not exported. This gap must not
            // hide later original executions from cross-turn deduplication.
            service
                .agent_turn_contexts_mut()
                .get_mut(&first.turn_id)
                .unwrap()
                .append_reference_event(
                    ContextSourceKind::RuntimeHint,
                    "provider retry scheduled",
                    "retry hint",
                )
                .unwrap();
            service
                .agent_turn_contexts_mut()
                .get_mut(&first.turn_id)
                .unwrap()
                .append_assistant_event(
                    "settled assistant",
                    "original observation",
                    mez_agent::ContextExecutionGroupId::new("original-execution").unwrap(),
                )
                .unwrap();
        }
        service.stop_agent_turn_for_pane("%1").unwrap();
        if deferred {
            admit_bookkeeping(&mut service);
        }
        let original = if deferred {
            assert!(store.inspect(&conversation).is_err());
            service
                .persistence
                .pending_transcript_entries(&conversation)
        } else {
            store.inspect(&conversation).unwrap()
        };
        let second = service
            .start_agent_prompt_turn("%1", "continue with correction")
            .unwrap();
        if deferred {
            settle_appends(&mut service);
        }
        if with_execution {
            crate::test_support::compaction_source::complete_task(
                &mut service,
                &second.turn_id,
                "corrected task completed",
                mez_agent::ProviderApiCompatibility::OpenAiResponses,
            );
        } else {
            service.stop_agent_turn_for_pane("%1").unwrap();
        }
        if deferred {
            admit_bookkeeping(&mut service);
            settle_appends(&mut service);
        }
        let rows = store.inspect(&conversation).unwrap();
        assert_eq!(&rows[..original.len()], original);
        let mut occurrences = std::collections::BTreeSet::new();
        let mut prompts = Vec::new();
        for row in &rows {
            if let Some(record) =
                TranscriptContextRecord::from_transcript_content(&row.content).unwrap()
            {
                assert!(
                    occurrences.insert(record.record().occurrence_id()),
                    "duplicate occurrence at row {}",
                    row.sequence
                );
                if let mez_agent::TranscriptContextEvent::TaskAdmission { content, .. } =
                    record.event()
                {
                    prompts.push((row.turn_id.as_str(), content.as_str().to_owned()));
                }
            }
        }
        assert_eq!(
            prompts,
            [
                (first.turn_id.as_str(), "original prompt".into()),
                (second.turn_id.as_str(), "continue with correction".into())
            ]
        );
        assert!(store.pending_append_receipts().unwrap().is_empty());
        service.checkpoint_agent_session_metadata().unwrap();
        if deferred {
            settle_appends(&mut service);
        }
        service.terminate_all_pane_processes().unwrap();
        let mut restarted = test_runtime_service();
        restarted.session.id = service.session().id.clone();
        restarted.set_agent_transcript_store(store.clone());
        assert_eq!(
            restarted
                .restore_agent_sessions_from_transcript_store()
                .unwrap(),
            1
        );
        restarted
            .agent_context_for_pane_prompt("%1", "after restart", 0)
            .unwrap();
        fs::remove_dir_all(store.root()).unwrap();
    }
}

/// Repeats the reported reuse-mode Stop/restart with two real action batches
/// and the accounted writer. Equal progress text must not collapse occurrences,
/// whether the original archive is durable or still pending at restart.
#[test]
fn runtime_stopped_loop_restart_preserves_original_execution_occurrences() {
    for ack_during_read in [None, Some(false), Some(true)] {
        assert_stopped_loop_restart_preserves_occurrences(true, ack_during_read);
    }
    assert_stopped_loop_restart_preserves_occurrences(false, None);
}

fn assert_stopped_loop_restart_preserves_occurrences(
    first_append_pending: bool,
    ack_during_read: Option<bool>,
) {
    let store = AgentTranscriptStore::new(temp_root("stopped-loop-occurrences"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    service.persistence.enable_transcript_adapter();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.session.set_pane_live_state("%1", false).unwrap();
    let cid = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();

    let mut first_rows = Vec::new();
    let mut archived_occurrences = std::collections::BTreeSet::new();
    let mut previous_turn = None;
    for (index, prompt) in ["inspect first", "inspect second"].into_iter().enumerate() {
        if index == 1 && !first_append_pending {
            // A logical high-water mark cannot authorize reconstructing a
            // previously committed archive that is no longer available.
            let path = store.transcript_path(&cid).unwrap();
            let held_path = path.with_extension("held-by-test");
            fs::rename(&path, &held_path).unwrap();
            let turn_count = service.agent_turn_ledger().turns().len();
            let refused = service.execute_agent_shell_command(
                &primary,
                "/loop --limit 3 do not admit without the archive",
            );
            fs::rename(&held_path, &path).unwrap();
            let refused = refused.unwrap();
            assert!(
                refused.contains("required transcript archive is missing"),
                "{refused}"
            );
            assert!(!service.agent_loop_is_active("%1"));
            assert_eq!(service.agent_turn_ledger().turns().len(), turn_count);
            assert_eq!(store.inspect(&cid).unwrap(), first_rows);
        }
        let input = format!("/loop --limit 3 {prompt}");
        let reply = if let Some(archive_missing) = ack_during_read.filter(|_| index == 1) {
            // Freeze the original pending owner in the actual command worker,
            // then acknowledge the physical append before executing the read.
            service.use_agent_source_preparation_adapter();
            let reply = service
                .execute_agent_shell_command(&primary, &input)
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
            settle_appends(&mut service);
            assert_eq!(store.inspect(&cid).unwrap(), first_rows);
            let path = store.transcript_path(&cid).unwrap();
            let held_path = path.with_extension("held-during-read");
            if archive_missing {
                fs::rename(&path, &held_path).unwrap();
            }
            let outcome = RuntimeSessionService::execute_deferred_agent_command(&work);
            assert!(matches!(
                outcome,
                crate::runtime::RuntimeAgentCommandAsyncOutcome::LoopSource(_)
            ));
            let turn_count = service.agent_turn_ledger().turns().len();
            let completed = service.complete_agent_command_work(&work, outcome);
            if archive_missing {
                fs::rename(&held_path, &path).unwrap();
                assert!(completed.unwrap());
                assert!(!service.agent_loop_is_active("%1"));
                assert_eq!(service.agent_turn_ledger().turns().len(), turn_count);
                assert_eq!(store.inspect(&cid).unwrap(), first_rows);
                assert_eq!(
                    service.agent_command_lifecycle_phase_for_tests("%1"),
                    Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Failed)
                );
                service.terminate_all_pane_processes().unwrap();
                fs::remove_dir_all(store.root()).unwrap();
                assert!(!store.root().exists());
                return;
            }
            assert!(completed.unwrap());
            reply
        } else {
            service
                .execute_agent_shell_command(&primary, &input)
                .unwrap()
        };
        assert!(service.agent_loop_is_active("%1"), "{reply}");
        let turn = service.agent_turn_ledger().turns().last().unwrap();
        assert_eq!(turn.conversation_id, cid);
        let turn_id = turn.turn_id.clone();
        assert_ne!(previous_turn.as_ref(), Some(&turn_id));
        if index == 1 && first_append_pending {
            settle_appends(&mut service);
            assert_eq!(store.inspect(&cid).unwrap(), first_rows);
        }
        let mut response = runtime_say_response(&turn_id, "same progress", false);
        response
            .action_batch
            .as_mut()
            .unwrap()
            .actions
            .push(mez_agent::AgentAction {
                id: format!("list-{index}"),
                payload: mez_agent::AgentActionPayload::ListAgents {
                    agent_type: None,
                    scope: None,
                },
            });
        let execution = service
            .execute_agent_turn_with_provider(
                &turn_id,
                &RuntimeBatchProvider { response },
                runtime_model_profile("runtime-batch", "test"),
            )
            .unwrap();
        let results = execution
            .action_results
            .iter()
            .map(|result| {
                assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
                assert_eq!(result.turn_id, turn_id);
                (result.action_id.as_str(), result.action_type)
            })
            .collect::<Vec<_>>();
        let list_id = format!("list-{index}");
        assert_eq!(
            results,
            [("say-1", "say"), (list_id.as_str(), "list_agents")]
        );

        let live = service.agent_turn_contexts()[&turn_id].chronology();
        let grouped = RuntimeSessionService::canonical_execution_occurrences(live).unwrap();
        let expected = live
            .iter()
            .filter_map(|event| {
                let record = event.record();
                (!archived_occurrences.contains(&record.occurrence_id()))
                    .then(|| {
                        grouped
                            .get(&event.sequence().get())
                            .map(|source| (record, source.clone()))
                    })
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            expected
                .iter()
                .filter(|(_, event)| matches!(
                    event,
                    mez_agent::TranscriptContextEvent::ExecutionBlock {
                        source: ContextSourceKind::ActionResult,
                        ..
                    }
                ))
                .count(),
            2,
            "both original action results must be present in live chronology"
        );
        service.stop_agent_turn_for_pane("%1").unwrap();
        assert!(!service.agent_loop_is_active("%1"));
        admit_bookkeeping(&mut service);
        let rows = if index == 0 && first_append_pending {
            assert!(store.inspect(&cid).is_err());
            service.persistence.pending_transcript_entries(&cid)
        } else {
            settle_appends(&mut service);
            store.inspect(&cid).unwrap()
        };
        assert!(rows.len() > first_rows.len());
        assert_eq!(&rows[..first_rows.len()], first_rows);
        assert!(
            rows[first_rows.len()..]
                .iter()
                .all(|row| row.turn_id == turn_id)
        );
        let mut archived = Vec::new();
        let mut task_roots = Vec::new();
        for row in &rows[first_rows.len()..] {
            if let Some(record) =
                TranscriptContextRecord::from_transcript_content(&row.content).unwrap()
            {
                assert!(
                    archived_occurrences.insert(record.record().occurrence_id()),
                    "duplicate occurrence at row {}",
                    row.sequence
                );
                if let mez_agent::TranscriptContextEvent::TaskAdmission { content, .. } =
                    record.event()
                {
                    let (user_prompt, _) = content
                        .as_str()
                        .split_once("\n\n[loop controller]\n")
                        .unwrap();
                    task_roots.push(user_prompt.to_owned());
                }
                if matches!(
                    record.event(),
                    mez_agent::TranscriptContextEvent::ExecutionBlock {
                        execution_group_id: Some(_),
                        ..
                    }
                ) {
                    assert_eq!(row.agent_id, "agent-%1");
                    assert_eq!(row.pane_id, "%1");
                    archived.push((record.record(), record.event().clone()));
                }
            }
        }
        assert_eq!(
            archived, expected,
            "persist exact original execution records for {turn_id}"
        );
        assert_eq!(task_roots, [prompt]);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        first_rows = rows;
        previous_turn = Some(turn_id);
    }
    service.checkpoint_agent_session_metadata().unwrap();
    settle_appends(&mut service);
    service.terminate_all_pane_processes().unwrap();
    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_transcript_store(AgentTranscriptStore::new(store.root()));
    assert_eq!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .unwrap(),
        1
    );
    assert_eq!(
        restarted.agent_shell_store().get("%1").unwrap().session_id,
        cid
    );
    restarted
        .agent_context_for_pane_prompt("%1", "after loop restart", 0)
        .unwrap();
    fs::remove_dir_all(store.root()).unwrap();
    assert!(!store.root().exists());
}
