//! The stopped SQLite executor keeps its original saved destination even when
//! the runtime's installed transcript store changes before late ingress.

use super::*;
use crate::runtime::PersistenceEvent;

const LATE_SQLITE: &str = "[late SQLite action result after interruption/v1]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Archive {
    Inline,
    InlineBehindPredecessor,
    Deferred,
    Refused,
}

#[tokio::test]
async fn budget_stopped_sqlite_result_archives_to_original_store() {
    Box::pin(saved_sqlite_result(Archive::Inline)).await;
}

#[tokio::test]
async fn budget_stopped_sqlite_result_retires_after_delayed_inline_append() {
    Box::pin(saved_sqlite_result(Archive::InlineBehindPredecessor)).await;
}

#[tokio::test]
async fn budget_stopped_sqlite_result_waits_for_original_append_ack() {
    Box::pin(saved_sqlite_result(Archive::Deferred)).await;
}

#[tokio::test]
async fn budget_stopped_sqlite_result_survives_archive_refusal() {
    Box::pin(saved_sqlite_result(Archive::Refused)).await;
}

async fn saved_sqlite_result(archive: Archive) {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    let original = service.agent_transcript_store().unwrap().clone();
    let replacement =
        crate::storage::transcript::AgentTranscriptStore::new(path.join("replacement"));
    let turn = &dispatch.turn;
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    service.set_config_root(path);
    service.use_provider_settlement_effect_adapter();
    let checks = std::panic::AssertUnwindSafe(async {
        let response = execution(&dispatch).await;
        service
            .apply_agent_provider_execution_async_for_tests(turn, &dispatch.model_profile, response)
            .await
            .unwrap();
        let work = next(&mut service);
        let claim = writer(&mut service, &work).await;
        let claim = tokio::task::spawn_blocking(move || claim.execute()).await.unwrap();
        let granted = service.finish_budget_persistence_claim(*claim).unwrap();
        let issued = work.issuance.clone();
        let executor = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*granted)
        });
        let outcome = executor.await.unwrap().unwrap();
        assert!(issued.claimed());
        assert_eq!(outcome.memory_results[0].1.status, mez_agent::ActionStatus::Succeeded);
        service.execute_agent_shell_command(&primary, "/stop").unwrap();
        let next = if archive == Archive::Refused {
            // Admit while the original budget checkpoint binding is valid.
            service.execute_agent_shell_command(&primary, "Check the replacement archive").unwrap();
            let offered = service.pending_agent_provider_tasks();
            assert_eq!(offered.len(), 1);
            let next = service.agent_turn_ledger().turn(&offered[0].turn_id).unwrap().clone();
            assert_ne!(next.turn_id, turn.turn_id);
            assert_eq!(next.conversation_id, turn.conversation_id);
            assert_eq!(service.agent_turn_transcript_store(&next.turn_id), Some(original.clone()));
            Some(next)
        } else {
            None
        };
        if archive == Archive::InlineBehindPredecessor {
            service.queue_sqlite_archive_test_predecessor(turn, original.clone(), &outcome);
        }
        service.set_agent_transcript_store(replacement.clone());
        if archive == Archive::Deferred {
            // Stop's existing archive is already saved. Hold only the late
            // diagnostic write, independently of the original effect and Stop.
            service.use_transcript_effect_adapter();
        }
        if archive == Archive::Refused {
            original.fail_transcript_append_attempts(u8::MAX);
        }
        let mut foreign = outcome.clone();
        foreign.issuance = Default::default();
        assert!(foreign.issuance.claim());
        let rejected = service
            .apply_agent_provider_persistence_settled_transition(foreign.clone())
            .await
            .unwrap();
        assert!(!rejected.applied && rejected.side_effects.is_empty());
        assert!(!service.retained_persistence_outcome_matches_for_tests(&foreign));
        for _ in 0..2 {
            let transition = service
                .apply_agent_provider_persistence_settled_transition(outcome.clone())
                .await
                .unwrap();
            assert!(!transition.applied && transition.side_effects.is_empty());
        }
        if archive == Archive::InlineBehindPredecessor {
            assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
            finish_next_candidate(&mut service).await;
            assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
            finish_next_candidate(&mut service).await;
            assert!(!service.retained_persistence_outcome_matches_for_tests(&outcome));
        }
        if archive == Archive::Deferred {
            assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
            let mut candidates = service.claim_bookkeeping_candidates();
            assert_eq!(candidates.len(), 1, "only the exact stale result is archived");
            let work = candidates.pop().unwrap();
            let (work, checked) = tokio::task::spawn_blocking(move || {
                let checked = work.execute();
                (work, checked)
            }).await.unwrap();
            assert!(service.complete_bookkeeping_candidate(work, checked).unwrap());
            let mut appends = service.drain_transcript_persistence_transition().side_effects.into_iter().filter_map(|effect| match effect {
                RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } => Some((store, path, batch)),
                _ => None,
            });
            let (target, path, batch) = appends.next().unwrap();
            assert!(appends.next().is_none());
            assert_eq!(path, original.transcript_path(&turn.conversation_id).unwrap());
            assert_eq!(batch.entries().len(), 1);
            assert!(batch.entries()[0].content.starts_with(LATE_SQLITE));
            assert!(!original.inspect(&turn.conversation_id).unwrap().iter().any(|row| row.content.starts_with(LATE_SQLITE)));
            let proposal = batch.clone();
            let bytes = tokio::task::spawn_blocking(move || target.commit_accounted_transcript_batch(&proposal, 1))
                .await.unwrap().unwrap();
            assert!(original.inspect(&turn.conversation_id).unwrap().contains(&batch.entries()[0]));
            assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
            let ack = |path| PersistenceEvent::TranscriptCompleted {
                conversation_id: turn.conversation_id.clone(),
                first_sequence: batch.first_sequence(),
                batch: batch.clone(),
                path,
                bytes,
            };
            let foreign = service.apply_persistence_transition(ack(path.with_extension("foreign"))).unwrap();
            assert!(!foreign.applied && foreign.side_effects.is_empty());
            assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
            assert!(service.apply_persistence_transition(ack(path.clone())).unwrap().applied);
            assert!(!service.retained_persistence_outcome_matches_for_tests(&outcome));
            let duplicate = service.apply_persistence_transition(ack(path)).unwrap();
            assert!(!duplicate.applied && duplicate.side_effects.is_empty());
            let redelivery = service.apply_agent_provider_persistence_settled_transition(outcome.clone()).await.unwrap();
            assert!(!redelivery.applied && redelivery.side_effects.is_empty());
            assert!(service.claim_bookkeeping_candidates().is_empty());
        }
        let rows = original.inspect(&turn.conversation_id).unwrap();
        let late = rows.iter().filter(|row| row.content.starts_with(LATE_SQLITE)).collect::<Vec<_>>();
        if archive == Archive::Refused {
            assert!(late.is_empty());
            assert!(service.ensure_completion_admission_open().is_ok());
            assert!(service.claim_bookkeeping_candidates().is_empty());
        } else {
            assert_eq!(late.len(), 1, "one late SQLite diagnostic in the original archive");
            assert_eq!(late[0].turn_id, turn.turn_id);
            assert_eq!(late[0].role, mez_agent::TranscriptRole::System);
            assert!(!late[0].content.contains("Generated budget persistence fact"));
        }
        assert!(!replacement.transcript_path(&turn.conversation_id).unwrap().exists());
        if archive == Archive::Refused {
            assert!(service.check_agent_history_admission(&turn.pane_id).is_ok());
            service.set_agent_transcript_store(original.clone());
            assert!(service.check_agent_history_admission(&turn.pane_id).is_err());
            service.set_agent_transcript_store(replacement.clone());
            // Preserve the binding's committed prefix in the healthy target.
            // An empty replacement is correctly rejected by checked history.
            assert!(!rows.is_empty());
            replacement.append_many(&rows).unwrap();
            service.queue_sqlite_archive_test_predecessor(turn, replacement.clone(), &outcome);
            finish_next_candidate(&mut service).await;
            let replaced = replacement.inspect(&turn.conversation_id).unwrap();
            assert_eq!(replaced.len(), rows.len() + 1);
            assert_eq!(&replaced[..rows.len()], rows.as_slice());
            assert_eq!(replaced.last().unwrap().content, "archive ordering fixture predecessor");

            let next = next.as_ref().unwrap();
            let offers_next = |service: &RuntimeSessionService| service.pending_agent_provider_tasks()
                .iter().any(|offer| offer.turn_id == next.turn_id);
            assert!(service.provider_ownership_for_tests(&next.turn_id).0);
            assert!(!offers_next(&service),
                "a healthy installed store must not advertise a turn bound to the blocked store");
            service.set_checked_turn_history_for_tests(next);
            assert_eq!(service.agent_turn_transcript_store(&next.turn_id), Some(replacement.clone()));
            assert!(offers_next(&service), "control: B is offered with B installed");
            service.set_agent_transcript_store(original.clone());
            assert!(offers_next(&service),
                "installing the blocked store must not hide a turn bound to the healthy store");
        }
        assert_eq!(service.retained_persistence_outcome_matches_for_tests(&outcome), archive == Archive::Refused);
        assert_eq!(service.agent_provider_persistence_generation(&turn.turn_id), None);
        assert!(!service.drain_provider_settlement_transition().side_effects.iter().any(|effect| matches!(effect,
            RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn.turn_id)));
    }).catch_unwind().await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = checks {
        std::panic::resume_unwind(panic);
    }
}

async fn finish_next_candidate(service: &mut RuntimeSessionService) {
    let mut candidates = service.claim_bookkeeping_candidates();
    assert_eq!(candidates.len(), 1);
    let work = candidates.pop().unwrap();
    let (work, checked) = tokio::task::spawn_blocking(move || {
        let checked = work.execute();
        (work, checked)
    })
    .await
    .unwrap();
    assert!(
        service
            .complete_bookkeeping_candidate(work, checked)
            .unwrap()
    );
}
