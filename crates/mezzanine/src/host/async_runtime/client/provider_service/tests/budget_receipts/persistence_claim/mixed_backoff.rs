//! A failed transcript retains its retry backoff before the next ordered
//! provider phase can publish. Paused Tokio time makes the delay observable
//! without a wall-clock sleep or a relaxed production allowance.

use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSideEffectServiceConfig, persistence_retirement::ProviderPhaseCustody,
    side_effects::run_async_persistence_side_effect_service_with_retirement,
};
use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

#[tokio::test(start_paused = true)]
async fn budget_persistence_mixed_flush_preserves_transcript_failure_backoff() {
    let Prepared {
        mut service,
        dispatch,
        store,
        member: _,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    let response = execution(&dispatch).await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let custody = ProviderPhaseCustody::default();
    let control = async {
        let result = std::panic::AssertUnwindSafe(async {
            use crate::host::async_runtime::tests::actor_fixture::{
                drain_after_metadata, settle_startup_retention,
            };
            settle_startup_retention(&handle).await;
            let mut completed = RuntimeEventBatch::new();
            completed.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: dispatch.turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(
                handle
                    .submit_runtime_events(completed)
                    .await
                    .unwrap()
                    .applied,
                1
            );
            let mut effects = drain_after_metadata(&handle).await;
            let index = effects
                .iter()
                .position(|effect| {
                    matches!(
                        effect,
                        RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                    )
                })
                .unwrap();
            let original = effects.remove(index);
            // Enroll an actual receipt first, then obstruct only its payload
            // destination. The real worker, not admission, must fail.
            let blocked = path.join("blocked-transcript-root");
            let failed_store = crate::storage::transcript::AgentTranscriptStore::new(blocked);
            let rows = crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                TranscriptEntry {
                    conversation_id: "backoff-fixture".into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "backoff-fixture-turn".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: "Generated backoff fixture".into(),
                },
            ])
            .unwrap();
            let failed_path = failed_store
                .transcript_path(rows.conversation_id())
                .unwrap();
            handle
                .queue_service_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
                    path: failed_path.clone(),
                    store: failed_store,
                    batch: rows.clone(),
                })
                .await
                .unwrap();
            handle
                .queue_runtime_side_effects(vec![original])
                .await
                .unwrap();
            std::fs::create_dir_all(&failed_path).unwrap();
            let idle = Duration::from_secs(10);
            let began = tokio::time::Instant::now();
            let report = run_async_persistence_side_effect_service_with_retirement(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 1,
                    drain_limit: 128,
                    idle_interval: idle,
                },
                |_, _| false,
                || true,
                Some(&custody),
            )
            .await
            .unwrap();
            assert_eq!(report.polls, 1);
            assert_eq!(report.failed, 1);
            assert_eq!(report.completed, 0);
            assert_eq!(report.submitted_events, 1);
            assert!(
                tokio::time::Instant::now().duration_since(began) >= idle,
                "transcript failure lost its retry backoff"
            );
            assert!(!path.join("memory.sqlite").exists());
            // The replacement starts by recovering the exact failed claim.
            // Remove the empty fixture obstruction before testing recovery.
            std::fs::remove_dir(&failed_path).unwrap();
            let report = run_async_persistence_side_effect_service_with_retirement(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 2,
                    drain_limit: 128,
                    idle_interval: idle,
                },
                |_, _| false,
                || true,
                Some(&custody),
            )
            .await
            .unwrap();
            assert_eq!(
                (report.failed, report.completed, report.submitted_events),
                (0, 2, 2)
            );
            assert!(failed_path.is_file());
            assert!(
                !handle
                    .owns_transcript_claim_for_tests(rows, failed_path)
                    .await
                    .unwrap()
            );
            assert!(path.join("memory.sqlite").is_file());
            assert!(
                !path.join("issues.sqlite").exists(),
                "the original phase must not issue its successor in the same poll"
            );
            handle.queue_runtime_side_effects(effects).await.unwrap();
        })
        .catch_unwind()
        .await;
        let joined = custody.retire_for_tests().await;
        handle.shutdown().await.unwrap();
        (result, joined)
    };
    let ((result, joined), mut exit) = tokio::join!(control, actor.run());
    let history = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, dispatch, store));
    history.expect("original history must join").unwrap();
    joined.expect("original phase must join before cleanup");
    root.cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
