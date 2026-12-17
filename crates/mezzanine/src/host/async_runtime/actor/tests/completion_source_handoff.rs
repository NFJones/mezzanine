//! Accepted worker completions transfer only newly ready dispatch sources.
//!
//! Real prompt/history admission and immutable history execution produce the
//! provider owner. Tests drive the actual actor completion boundary under its
//! unchanged finite allowance, without inference, native children, timer or
//! provider execution. Bookkeeping also settles its actual append-receipt
//! admission worker before storage cleanup, not final transcript persistence.

use super::super::*;
use super::replay_epoch_publication::settle_receipt_prerequisite_writes;

/// Owns generated stores until after the directly driven actor is dropped.
struct FixtureRoot(std::path::PathBuf);

impl Drop for FixtureRoot {
    /// Cleanup never replaces the primary test outcome with a second panic.
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("completion handoff fixture cleanup failed: {error}");
        }
    }
}

/// With only one slot free, the overlay must transfer it to prompt history.
/// Stop cancels adoption, not custody of the running native worker's slot.
/// Only the replacement prompt may commit the waiting peer occurrence.
#[tokio::test(flavor = "current_thread")]
async fn prompt_history_native_worker_retains_capacity_after_stop() {
    qualify_prompt_history_peer_receipt(PromptReceiveFault::Presentation).await;
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_history_peer_receipt_recovers_original_turn() {
    for fault in [
        PromptReceiveFault::AfterContext,
        PromptReceiveFault::AfterCursor,
    ] {
        qualify_prompt_history_peer_receipt(fault).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_history_peer_precommit_refusal_preserves_unread_message() {
    qualify_prompt_history_peer_receipt(PromptReceiveFault::BeforeCommit).await;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptReceiveFault {
    Presentation,
    BeforeCommit,
    AfterContext,
    AfterCursor,
}

async fn qualify_prompt_history_peer_receipt(fault: PromptReceiveFault) {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    use crate::host::async_runtime::{
        AsyncAgentProviderServiceConfig, AsyncRuntimeSideEffectServiceConfig,
        run_async_agent_provider_service, run_async_persistence_side_effect_service,
        tests::fixtures::{
            async_provider_concurrency_read_http_request,
            async_provider_concurrency_write_chat_content_response,
        },
    };
    use futures_util::FutureExt;
    use mez_agent::messaging::{Envelope, MessageScope, Recipient};

    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-prompt-native-capacity-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir(&root.0).unwrap();
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    service.set_pane_current_working_directory("%1", root.0.clone());
    service.set_agent_transcript_store(crate::storage::transcript::AgentTranscriptStore::new(
        root.0.join("transcripts"),
    ));
    let listener = if matches!(
        fault,
        PromptReceiveFault::Presentation | PromptReceiveFault::BeforeCommit
    ) {
        None
    } else {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        service.set_auth_store(crate::security::auth::AuthStore::new(
            crate::security::auth::AuthPaths::under_config_root(&root.0),
        ));
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "prompt-receive-provider".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: format!(
                    r#"
[agents]
default_provider = "local-chat"
default_model_profile = "default"
session_title_policy = "first_prompt"
[providers.local-chat]
kind = "openai-compatible"
base_url = "http://{address}/v1"
models = ["local-chat-model"]
default_model = "local-chat-model"
[providers.local-chat.options]
maap_output = "structured_json"
structured_output = "json_schema"
[model_profiles.default]
provider = "local-chat"
model = "local-chat-model"
"#
                ),
            }])
            .unwrap();
        Some(listener)
    };
    let primary = service
        .attach_primary("prompt-primary", true, Size::new(160, 24).unwrap(), 10)
        .unwrap();
    if listener.is_some() {
        service
            .start_initial_pane_process(Some("cat >/dev/null"))
            .unwrap();
    }
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let held = (0..7)
        .map(|_| actor.service.reserve_agent_source_preparation().unwrap())
        .collect::<Vec<_>>();
    let workers = actor.retain_history_workers_for_tests();
    let (started, release) = workers.hold_next_native_prompt();

    let scenario = async {
        let last_slot = actor.service.reserve_agent_source_preparation().unwrap();
        let refused = actor
            .service
            .execute_agent_shell_control_command(&primary, "capacity refused fixture prompt")
            .unwrap();
        assert!(
            refused.contains("source preparation capacity unavailable"),
            "{refused}"
        );
        assert!(!actor.service.agent_command_is_active("%1"));
        assert!(
            actor
                .service
                .take_pending_agent_history_preparations()
                .is_empty()
        );
        let screen = actor
            .service
            .pane_screen("%1")
            .map(|screen| screen.normal_content_lines().join(" "))
            .unwrap_or_default();
        assert!(
            !screen.contains("capacity refused fixture prompt"),
            "{screen}"
        );
        drop(last_slot);

        let response = actor
            .service
            .execute_agent_shell_control_command(&primary, "held prompt")
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["command"], "prompt");
        actor.dispatch_pending_agent_prompt_history();
        let overlay = next_completion(&mut actor).await;
        assert!(
            matches!(&overlay, AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation { outcome, .. } if outcome.is_ok())
        );
        Box::pin(actor.handle_request(overlay)).await;
        started.notified().await;

        // Put one original occurrence in the delivery ledger without running a
        // separate idle-receive sweep. Only prompt admission may consume it.
        let now = crate::runtime::current_unix_millis();
        let recipient = actor
            .service
            .ensure_runtime_message_identity("agent-%1", None, "agent", &[], now)
            .unwrap()
            .agent_id;
        let sender = actor
            .service
            .ensure_runtime_message_identity("agent-prompt-fixture", None, "agent", &[], now)
            .unwrap();
        actor
            .service
            .message_service_mut()
            .subscribe_from_retained_start(&recipient)
            .unwrap();
        let cursor = |service: &crate::runtime::RuntimeSessionService| {
            service
                .message_service()
                .subscription(&recipient)
                .unwrap()
                .last_sequence
        };
        let before = cursor(&actor.service);
        let payload = "one retained prompt message";
        let message_id = "prompt-fixture-mail";
        let sender_id = sender.agent_id.clone();
        let accepted = actor
            .service
            .message_service_mut()
            .accept_at_with_scope(
                &sender_id,
                Envelope {
                    protocol: "mmp/1",
                    id: message_id.into(),
                    message_type: "send".into(),
                    time: format!("runtime:{now}"),
                    sender,
                    recipient: Recipient::Agent(recipient.clone()),
                    correlation_id: None,
                    ttl_ms: None,
                    content_type: "text/plain; charset=utf-8".into(),
                    payload: payload.into(),
                    extension_fields: Vec::new(),
                },
                MessageScope::Session,
                now,
            )
            .unwrap();
        assert_eq!(cursor(&actor.service), before);

        let stop = actor
            .service
            .execute_agent_shell_command(&primary, "/stop")
            .unwrap();
        assert!(stop.contains("command_cancelled=true"), "{stop}");
        assert!(!actor.service.agent_command_is_active("%1"));
        let still_occupied = actor.service.reserve_agent_source_preparation().is_err();
        release.send(()).unwrap();

        let history = next_completion(&mut actor).await;
        assert!(
            matches!(&history, AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation { dispatch, history, worker_elapsed_ms: Some(_), .. }
                if history.is_ok() && dispatch.worker_receipt.is_none()),
            "the cancelled worker can finish the read but must not commit"
        );
        // Capacity comes back when native work exits, not when the actor
        // processes the callback (which is still held by this fixture).
        assert!(actor.service.reserve_agent_source_preparation().is_ok());
        Box::pin(actor.handle_request(history)).await;
        assert!(actor.service.agent_turn_ledger().turns().is_empty());
        assert!(actor.service.agent_turn_contexts().is_empty());
        assert!(actor.service.pending_agent_provider_tasks().is_empty());
        assert!(
            actor
                .service
                .snapshot_unsettled_received_peer_message_presentations()
                .is_empty()
        );
        assert_eq!(cursor(&actor.service), before);
        let pending = actor
            .service
            .message_service()
            .receive_subscribed(&recipient, now, 2)
            .unwrap();
        assert_eq!(pending.messages.len(), 1);
        assert_eq!(pending.messages[0].sequence, accepted.sequence);

        match fault {
            PromptReceiveFault::Presentation => actor
                .service
                .fail_next_received_peer_message_presentation_for_tests(),
            PromptReceiveFault::BeforeCommit => {
                actor.service.fail_next_peer_message_turn_commit_for_tests()
            }
            PromptReceiveFault::AfterContext => actor
                .service
                .fail_next_peer_message_receive_after_context_storage_for_tests(),
            PromptReceiveFault::AfterCursor => actor
                .service
                .fail_next_peer_message_receive_after_cursor_advance_for_tests(),
        }
        actor
            .service
            .execute_agent_shell_control_command(&primary, "distinct replacement prompt")
            .unwrap();
        actor.dispatch_pending_agent_prompt_history();
        let overlay = next_completion(&mut actor).await;
        Box::pin(actor.handle_request(overlay)).await;
        let history = next_completion(&mut actor).await;
        assert!(
            matches!(&history, AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation { dispatch, history, .. }
                if history.is_ok() && dispatch.worker_receipt.as_ref().is_some_and(|receipt| receipt.admitted()))
        );
        assert_eq!(
            cursor(&actor.service),
            before,
            "worker commit alone cannot acknowledge mail"
        );
        Box::pin(actor.handle_request(history)).await;
        if fault == PromptReceiveFault::BeforeCommit {
            assert_eq!(cursor(&actor.service), before);
            assert!(actor.service.agent_turn_ledger().turns().is_empty());
            assert!(actor.service.agent_turn_contexts().is_empty());
            assert!(actor.service.pending_agent_provider_tasks().is_empty());
            assert!(
                actor
                    .service
                    .snapshot_unsettled_received_peer_message_presentations()
                    .is_empty()
            );
            assert!(!actor.service.agent_command_is_active("%1"));

            actor
                .service
                .execute_agent_shell_control_command(&primary, "retry after refused receive")
                .unwrap();
            actor.dispatch_pending_agent_prompt_history();
            let overlay = next_completion(&mut actor).await;
            Box::pin(actor.handle_request(overlay)).await;
            let history = next_completion(&mut actor).await;
            assert_eq!(cursor(&actor.service), before);
            Box::pin(actor.handle_request(history)).await;
        }
        let [original] = actor.service.agent_turn_ledger().turns() else {
            panic!("expected one replacement turn for {fault:?}");
        };
        let turn_id = original.turn_id.clone();
        if matches!(
            fault,
            PromptReceiveFault::AfterContext | PromptReceiveFault::AfterCursor
        ) {
            assert!(actor.service.pending_agent_provider_tasks().is_empty());
            assert_eq!(
                cursor(&actor.service),
                if fault == PromptReceiveFault::AfterContext {
                    before
                } else {
                    accepted.sequence
                },
                "{fault:?}"
            );
            assert_eq!(
                actor
                    .service
                    .snapshot_unsettled_received_peer_message_presentations()
                    .len(),
                usize::from(fault == PromptReceiveFault::AfterCursor),
                "snapshots cannot publish a pre-cursor receipt"
            );
            assert!(actor.service.agent_turn_contexts().contains_key(&turn_id));

            // Normal delivery maintenance reconciles the canonical receive,
            // not the prompt. It must release the exact queued turn once.
            for generation in [1, 2] {
                let previous_sources = actor.ready_dispatch_sources();
                actor
                    .service
                    .apply_peer_message_delivery_timer(now, generation)
                    .unwrap();
                actor.queue_newly_ready_dispatch_sources(previous_sources);
                let tasks = actor.service.pending_agent_provider_tasks();
                assert_eq!(tasks.len(), 1, "{fault:?}, sweep {generation}");
                assert_eq!(tasks[0].turn_id, turn_id);
            }
        }
        assert_eq!(cursor(&actor.service), accepted.sequence);
        assert!(
            actor
                .service
                .message_service()
                .receive_subscribed(&recipient, now, 2)
                .unwrap()
                .messages
                .is_empty()
        );
        let turns = actor.service.agent_turn_ledger().turns();
        let [turn] = turns else {
            panic!("expected only the replacement turn, got {turns:?}");
        };
        assert_eq!(turn.turn_id, turn_id);
        if fault == PromptReceiveFault::Presentation {
            let receipts = actor
                .service
                .snapshot_unsettled_received_peer_message_presentations();
            let [receipt] = receipts.as_slice() else {
                panic!("expected one retained receipt, got {receipts:?}");
            };
            assert_eq!(receipt.turn_id, turn.turn_id);
            assert_eq!(receipt.conversation_id, turn.conversation_id);
            assert_eq!(receipt.recipient_agent_id, recipient.as_str());
            assert_eq!(receipt.sequence, accepted.sequence);
            assert_eq!(
                receipt.identity,
                format!(
                    "peer-message recipient={recipient} sequence={} id={message_id}",
                    accepted.sequence
                )
            );
        }
        let context = &actor.service.agent_turn_contexts()[&turn.turn_id];
        assert_eq!(
            context
                .blocks()
                .iter()
                .filter(|block| block.label.contains(message_id) && block.content.contains(payload))
                .count(),
            1
        );
        assert!(
            !context
                .blocks()
                .iter()
                .any(|block| block.content == "held prompt")
        );
        assert!(
            still_occupied,
            "Stop released capacity before native history exited"
        );
        (turn_id, payload)
    };
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        std::panic::AssertUnwindSafe(scenario).catch_unwind(),
    )
    .await;
    drop(held);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), workers.join()).await;
    let (turn_id, payload) = match outcome.expect("native prompt capacity scenario timed out") {
        Ok(original) => original,
        Err(panic) => std::panic::resume_unwind(panic),
    };
    assert_eq!(
        joined.unwrap().unwrap(),
        if fault == PromptReceiveFault::BeforeCommit {
            6
        } else {
            4
        }
    );

    if let Some(listener) = listener {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let client = async {
            let done = AtomicBool::new(false);
            let provider = Box::pin(run_async_agent_provider_service(
                &handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                |_, _| done.load(Ordering::SeqCst),
            ));
            let observe = async {
                loop {
                    run_async_persistence_side_effect_service(
                        &handle,
                        AsyncRuntimeSideEffectServiceConfig {
                            max_polls: 4,
                            drain_limit: 64,
                            idle_interval: Duration::from_millis(1),
                        },
                        |_, _| false,
                    )
                    .await
                    .unwrap();
                    let (state, _) = handle
                        .provider_turn_state_and_ownership_for_tests(&turn_id)
                        .await
                        .unwrap();
                    match state {
                        Some(mez_agent::AgentTurnState::Completed) => break,
                        Some(mez_agent::AgentTurnState::Running) => (),
                        other => panic!("unexpected recovered turn state: {other:?}"),
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                done.store(true, Ordering::SeqCst);
            };
            let server = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = async_provider_concurrency_read_http_request(&mut stream).await;
                assert_eq!(request.matches(payload).count(), 1);
                assert_eq!(request.matches("distinct replacement prompt").count(), 1);
                let response = serde_json::json!({
                    "rationale": "complete the recovered prompt",
                    "actions": [{
                        "type": "say",
                        "status": "final",
                        "content_type": "text/plain; charset=utf-8",
                        "text": "recovered prompt executed"
                    }]
                });
                async_provider_concurrency_write_chat_content_response(
                    &mut stream,
                    "local-chat-model",
                    &response.to_string(),
                )
                .await;
            };
            let provider_scenario = async { tokio::join!(provider, observe, server).0 };
            let outcome = std::panic::AssertUnwindSafe(tokio::time::timeout(
                Duration::from_secs(10),
                provider_scenario,
            ))
            .catch_unwind()
            .await;
            handle.shutdown().await.unwrap();
            outcome
        };
        let (outcome, mut exit) = tokio::join!(
            Box::pin(client),
            Box::pin(async move { Box::new(actor.run().await) })
        );
        let retirement = exit.service.terminate_all_pane_processes();
        let diagnostic = || {
            exit.service
                .pane_screen("%1")
                .map(|screen| screen.normal_content_lines())
        };
        let report = match outcome {
            Ok(Ok(report)) => report.unwrap(),
            Ok(Err(_)) => panic!(
                "recovered provider timed out for {fault:?}: {:?}",
                diagnostic()
            ),
            Err(panic) => {
                eprintln!("{fault:?}: {:?}", diagnostic());
                std::panic::resume_unwind(panic);
            }
        };
        assert_eq!(report.executions, 1);
        assert_eq!(exit.service.agent_turn_ledger().turns().len(), 1);
        assert!(exit.service.pending_agent_provider_tasks().is_empty());
        retirement.unwrap();
    }
}

/// Neither project registration nor explicit skill expansion can fall back to
/// live actor-side discovery when the original worker has already returned.
#[tokio::test(flavor = "current_thread")]
async fn first_prompt_preserves_uncached_pty_directory_and_prepared_skill() {
    let (fixture, mut service, primary) = super::replay_epoch_publication::setup();
    let config = fixture.root.join("config");
    let skill = config.join("skills/review/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        &skill,
        "---\nname: review\ndescription: Review workflow\n---\n\nOriginal worker document.\n",
    )
    .unwrap();
    service.set_config_root(config);
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.remove_pane_current_working_directory("%1");
    let cwd = service.pane_current_working_directory("%1").unwrap();
    let expected = mez_agent::messaging::ProjectMembership::from_canonical_root(
        crate::security::project::discover_project_root(&cwd)
            .canonicalize()
            .unwrap(),
    );
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    actor
        .service
        .execute_agent_shell_control_command(&primary, "$review check the diff")
        .unwrap();
    actor.dispatch_pending_agent_prompt_history();
    let overlay = next_completion(&mut actor).await;
    Box::pin(actor.handle_request(overlay)).await;
    let history = next_completion(&mut actor).await;
    std::fs::remove_file(skill).unwrap();
    Box::pin(actor.handle_request(history)).await;
    let tasks = actor.service.pending_agent_provider_tasks();
    let context = &actor.service.agent_turn_contexts()[&tasks[0].turn_id];
    assert!(
        context
            .blocks()
            .iter()
            .any(|b| b.label == "explicit skill review"
                && b.content.contains("Original worker document.")
                && b.content.contains("check the diff"))
    );
    let id = mez_core::ids::AgentId::opaque("agent-%1").unwrap();
    assert_eq!(
        actor
            .service
            .message_service()
            .registered_identity(&id)
            .unwrap()
            .project_scope,
        Some(expected.scope_id())
    );
    actor.service.terminate_all_pane_processes().unwrap();
    drop(actor);
    assert_eq!(workers.join().await.unwrap(), 2);
}

/// The first native registration must use the worker's project observation.
/// A repository boundary added after that observation is not actor input.
#[tokio::test(flavor = "current_thread")]
async fn first_prompt_uses_worker_project_membership() {
    use mez_agent::messaging::ProjectMembership;
    use mez_core::ids::AgentId;

    let (fixture, mut service, primary) = super::replay_epoch_publication::setup();
    let project = fixture.root.join("project");
    let cwd = project.join("nested");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let expected = ProjectMembership::from_canonical_root(project.canonicalize().unwrap());
    service.set_pane_current_working_directory("%1", cwd.clone());
    let recipient = AgentId::opaque("agent-%1").unwrap();
    assert!(
        service
            .message_service()
            .registered_identity(&recipient)
            .is_none()
    );
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    actor
        .service
        .execute_agent_shell_control_command(&primary, "first prompt with a project")
        .unwrap();
    actor.dispatch_pending_agent_prompt_history();
    let overlay = next_completion(&mut actor).await;
    Box::pin(actor.handle_request(overlay)).await;
    let completion = next_completion(&mut actor).await;
    assert!(matches!(&completion,
        AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation { dispatch, history, .. }
            if history.is_ok() && dispatch.worker_receipt.as_ref().is_some_and(|receipt| receipt.admitted())
    ));
    assert!(
        actor
            .service
            .message_service()
            .registered_identity(&recipient)
            .is_none()
    );
    std::fs::create_dir(cwd.join(".git")).unwrap();
    Box::pin(actor.handle_request(completion)).await;
    let identity = actor
        .service
        .message_service()
        .registered_identity(&recipient)
        .unwrap();
    assert_eq!(identity.project_scope, Some(expected.scope_id()));
    assert_eq!(actor.service.pending_agent_provider_tasks().len(), 1);
    drop(actor);
    assert_eq!(workers.join().await.unwrap(), 2);
}

/// Closing ingress revokes the issued decision even when the caller retains
/// the returned service. Physical capacity is not returned until the read ends.
#[tokio::test(flavor = "current_thread")]
async fn prompt_history_shutdown_revokes_claim_but_not_native_capacity() {
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary("shutdown", true, Size::new(160, 24).unwrap(), 10)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let held = (0..7)
        .map(|_| actor.service.reserve_agent_source_preparation().unwrap())
        .collect::<Vec<_>>();
    let workers = actor.retain_history_workers_for_tests();
    let (started, release) = workers.hold_next_native_prompt();
    actor
        .service
        .execute_agent_shell_control_command(&primary, "close during history")
        .unwrap();
    actor.dispatch_pending_agent_prompt_history();
    let client = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(client, Box::pin(actor.run()));
    assert!(!exit.service.agent_command_is_active("%1"));
    assert!(exit.service.reserve_agent_source_preparation().is_err());
    release.send(()).unwrap();
    assert_eq!(workers.join().await.unwrap(), 2);
    assert!(exit.service.reserve_agent_source_preparation().is_ok());
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    drop(held);
}

/// Source replacement must prevent history adoption in either order. If the
/// worker commits first, the actor must still refuse its undelivered receipt.
#[tokio::test(flavor = "current_thread")]
async fn prompt_history_worker_is_fenced_across_source_replacement() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

    #[derive(Clone, Copy, Debug)]
    enum Change {
        Detach,
        Store,
        AttachStore,
        Policy,
        Objective,
        ConfigRoot,
        ContextDocument,
    }
    for (change, commit_first) in [
        Change::Detach,
        Change::Store,
        Change::AttachStore,
        Change::Policy,
        Change::Objective,
        Change::ConfigRoot,
        Change::ContextDocument,
    ]
    .into_iter()
    .flat_map(|change| [(change, false), (change, true)])
    {
        let root = FixtureRoot(std::env::temp_dir().join(format!(
            "mez-prompt-source-replacement-{:032x}",
            rand::random::<u128>()
        )));
        std::fs::create_dir(&root.0).unwrap();
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        service.set_pane_current_working_directory("%1", root.0.clone());
        if matches!(change, Change::ContextDocument) {
            service.set_config_root(root.0.join("config"));
        }
        if !matches!(change, Change::AttachStore) {
            service.set_agent_transcript_store(
                crate::storage::transcript::AgentTranscriptStore::new(root.0.join("original")),
            );
        }
        let size = Size::new(160, 24).unwrap();
        let primary = service
            .attach_primary("prompt-source", true, size, 10)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let (_handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let workers = actor.retain_history_workers_for_tests();
        let (started, release) = workers.hold_next_native_prompt();

        actor
            .service
            .execute_agent_shell_control_command(&primary, "held source")
            .unwrap();
        actor.dispatch_pending_agent_prompt_history();
        let overlay = next_completion(&mut actor).await;
        assert!(
            matches!(&overlay, AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation { dispatch, .. }
            if dispatch.worker_receipt.is_some())
        );
        Box::pin(actor.handle_request(overlay)).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();

        let (committed, release) = if commit_first {
            release.send(()).unwrap();
            (Some(next_completion(&mut actor).await), None)
        } else {
            (None, Some(release))
        };
        match change {
            Change::Detach => actor.service.detach_primary(&primary, size).unwrap(),
            Change::Store | Change::AttachStore => actor.service.set_agent_transcript_store(
                crate::storage::transcript::AgentTranscriptStore::new(root.0.join("replacement")),
            ),
            Change::ConfigRoot => actor.service.set_config_root(root.0.join("config-root")),
            Change::ContextDocument => {
                let reply = actor
                    .service
                    .execute_agent_shell_control_command(
                        &primary,
                        "/context-doc create --scope global --title 'Updated context'",
                    )
                    .unwrap();
                assert!(reply.contains("context document created"), "{reply}");
            }
            Change::Objective => {
                let reply = actor
                    .service
                    .execute_agent_shell_control_command(
                        &primary,
                        "/objective Preserve the latest objective",
                    )
                    .unwrap();
                assert!(reply.contains("source=user"), "{reply}");
            }
            Change::Policy => {
                actor
                    .service
                    .replace_config_layers(vec![ConfigLayer {
                        name: "held-prompt-policy".into(),
                        path: None,
                        format: ConfigFormat::Toml,
                        scope: ConfigScope::Primary,
                        trusted: true,
                        text: "[history]\nlines = 701\n".into(),
                    }])
                    .unwrap();
                assert_eq!(actor.service.terminal_history_limit(), 701);
            }
        }
        let completion = if let Some(completion) = committed {
            completion
        } else {
            release.unwrap().send(()).unwrap();
            next_completion(&mut actor).await
        };
        assert!(
            matches!(&completion, AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation { dispatch, history, .. }
            if history.is_ok() && dispatch.history_admission.is_some() != matches!(change, Change::AttachStore) &&
                match &dispatch.worker_receipt {
                    Some(receipt) => commit_first && receipt.admitted(),
                    None => !commit_first,
                }),
            "{change:?}, commit_first={commit_first}"
        );
        Box::pin(actor.handle_request(completion)).await;
        assert!(!actor.service.agent_command_is_active("%1"));
        assert!(actor.service.agent_turn_ledger().turns().is_empty());
        assert!(actor.service.pending_agent_provider_tasks().is_empty());
        drop(actor);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), workers.join())
                .await
                .unwrap()
                .unwrap(),
            2
        );
    }
}

/// A frozen source change invalidates queued work even if the exact source is
/// restored before dispatch, when there is still no worker claim to revoke.
#[tokio::test(flavor = "current_thread")]
async fn queued_prompt_overlay_refuses_changed_frozen_replay_binding() {
    for (restore, transferred) in [(false, false), (true, false), (true, true)] {
        let (_fixture, mut service, primary) = super::replay_epoch_publication::setup();
        let original = service.freeze_agent_replay_history("%1").unwrap().unwrap();
        let target = String::from(mez_agent::ContextBlockOccurrenceId::allocate());
        service
            .bind_ephemeral_replay_history("%1", &target, &original, None)
            .unwrap();
        let binding = service
            .frozen_replay_binding("%1", &target)
            .unwrap()
            .clone();
        let (_handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let workers = actor.retain_history_workers_for_tests();
        actor
            .service
            .execute_agent_shell_control_command(&primary, "queued frozen history")
            .unwrap();
        actor
            .service
            .set_frozen_replay_binding("%1", Some(binding.clone()));
        assert!(actor.service.agent_command_is_active("%1"));

        // The command still owns the overlay between queue transfer and claim.
        let dispatch = transferred.then(|| {
            let dispatch = actor.service.take_pending_agent_history_preparations();
            assert_eq!(dispatch.len(), 1);
            dispatch
        });
        actor.service.set_frozen_replay_binding("%1", None);
        if restore {
            actor.service.set_frozen_replay_binding("%1", Some(binding));
        }
        if let Some(dispatch) = dispatch {
            actor.dispatch_agent_history_preparations(dispatch);
        } else {
            actor.dispatch_pending_agent_prompt_history();
        }
        let active = actor.service.agent_command_is_active("%1");
        assert!(actor.service.agent_turn_ledger().turns().is_empty());
        assert!(actor.service.pending_agent_provider_tasks().is_empty());
        drop(actor);
        let started = tokio::time::timeout(std::time::Duration::from_secs(5), workers.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(started, 0, "restore={restore}, transferred={transferred}");
        assert!(!active, "restore={restore}, transferred={transferred}");
    }
}

/// A NoStore binding can change without changing pane, CID, counters, or policy.
/// Neither committing a decision nor queuing its receipt defeats that fence.
#[tokio::test(flavor = "current_thread")]
async fn prompt_workers_are_fenced_when_frozen_replay_binding_is_removed() {
    for (history_gate, commit_first) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let (_fixture, mut service, primary) = super::replay_epoch_publication::setup();
        let original = service.freeze_agent_replay_history("%1").unwrap().unwrap();
        let target = String::from(mez_agent::ContextBlockOccurrenceId::allocate());
        service
            .bind_ephemeral_replay_history("%1", &target, &original, None)
            .unwrap();
        let (_handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let workers = actor.retain_history_workers_for_tests();
        let overlay_gate = (!history_gate).then(|| workers.hold_next_overlay());
        let history_worker_gate = history_gate.then(|| workers.hold_next_native_prompt());
        actor
            .service
            .execute_agent_shell_control_command(&primary, "held frozen history")
            .unwrap();
        actor.dispatch_pending_agent_prompt_history();

        let (started, release_worker): (_, Box<dyn FnOnce()>) =
            if let Some((started, release)) = history_worker_gate {
                let overlay = next_completion(&mut actor).await;
                Box::pin(actor.handle_request(overlay)).await;
                (started, Box::new(|| release.send(()).unwrap()))
            } else {
                let (started, release) = overlay_gate.unwrap();
                (started, Box::new(move || release.notify_one()))
            };
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let mut release_worker = Some(release_worker);
        let committed = if commit_first {
            release_worker.take().unwrap()();
            Some(next_completion(&mut actor).await)
        } else {
            None
        };
        actor.service.set_frozen_replay_binding("%1", None);
        let completion = if let Some(completion) = committed {
            completion
        } else {
            release_worker.take().unwrap()();
            next_completion(&mut actor).await
        };
        let decision = match &completion {
            AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
                dispatch,
                history,
                ..
            } if history_gate && history.is_ok() => dispatch.worker_receipt.as_ref(),
            AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation {
                dispatch,
                outcome,
                ..
            } if !history_gate && outcome.is_ok() => dispatch.worker_receipt.as_ref(),
            _ => panic!("expected successful source reads at gate history={history_gate}"),
        };
        let worker_admitted = decision.map(|receipt| receipt.admitted());
        Box::pin(actor.handle_request(completion)).await;
        let command_active = actor.service.agent_command_is_active("%1");
        let turn_count = actor.service.agent_turn_ledger().turns().len();
        let provider_pending = !actor.service.pending_agent_provider_tasks().is_empty();
        drop(actor);
        tokio::time::timeout(std::time::Duration::from_secs(5), workers.join())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(worker_admitted, commit_first.then_some(true));
        assert!(
            !command_active,
            "history={history_gate}, commit first={commit_first}"
        );
        assert_eq!(turn_count, 0);
        assert!(!provider_pending);
    }
}

/// Policy or history source replacement prevents the overlay decision from
/// authorizing hooks, even if the worker already committed its receipt.
#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_worker_is_fenced_across_policy_replacement() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

    #[derive(Clone, Copy)]
    enum Change {
        Policy,
        Store,
        ConfigRoot,
        ContextDocument,
    }
    for (change, commit_first) in [
        Change::Policy,
        Change::Store,
        Change::ConfigRoot,
        Change::ContextDocument,
    ]
    .into_iter()
    .flat_map(|change| [(change, false), (change, true)])
    {
        let root = FixtureRoot(std::env::temp_dir().join(format!(
            "mez-prompt-overlay-replacement-{:032x}",
            rand::random::<u128>()
        )));
        std::fs::create_dir(&root.0).unwrap();
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        service.set_pane_current_working_directory("%1", root.0.clone());
        if matches!(change, Change::ContextDocument) {
            service.set_config_root(root.0.join("config"));
        }
        let primary = service
            .attach_primary("overlay-replacement", true, Size::new(160, 24).unwrap(), 10)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let (_handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let workers = actor.retain_history_workers_for_tests();
        let (started, release) = workers.hold_next_overlay();
        actor
            .service
            .execute_agent_shell_control_command(&primary, "held overlay policy")
            .unwrap();
        actor.dispatch_pending_agent_prompt_history();
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();

        let committed = if commit_first {
            release.notify_one();
            Some(next_completion(&mut actor).await)
        } else {
            None
        };
        match change {
            Change::Store => actor.service.set_agent_transcript_store(
                crate::storage::transcript::AgentTranscriptStore::new(root.0.join("replacement")),
            ),
            Change::ConfigRoot => actor.service.set_config_root(root.0.join("config-root")),
            Change::ContextDocument => {
                let reply = actor
                    .service
                    .execute_agent_shell_control_command(
                        &primary,
                        "/context-doc create --scope global --title 'Updated context'",
                    )
                    .unwrap();
                assert!(reply.contains("context document created"), "{reply}");
            }
            Change::Policy => actor
                .service
                .replace_config_layers(vec![ConfigLayer {
                    name: "replacement-policy".into(),
                    path: None,
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: "[history]\nlines = 702\n".into(),
                }])
                .map(|_| ())
                .unwrap(),
        }
        let completion = if let Some(completion) = committed {
            completion
        } else {
            release.notify_one();
            next_completion(&mut actor).await
        };
        assert!(matches!(
            &completion,
            AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation { dispatch, outcome, .. }
                if outcome.is_ok() && dispatch.worker_receipt.is_some() == commit_first
        ));
        Box::pin(actor.handle_request(completion)).await;
        if matches!(change, Change::Policy) {
            assert_eq!(actor.service.terminal_history_limit(), 702);
        }
        assert!(!actor.service.agent_command_is_active("%1"));
        assert!(actor.service.agent_turn_ledger().turns().is_empty());
        assert!(actor.service.pending_agent_provider_tasks().is_empty());
        drop(actor);
        assert_eq!(workers.join().await.unwrap(), 1);
    }
}

/// Pause revokes a retained submission even when its overlay worker already
/// committed. Later delivery cannot enter submit hooks or adopt a new owner.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_pause_fences_overlay_worker_after_resume() {
    for commit_first in [false, true] {
        let root = FixtureRoot(std::env::temp_dir().join(format!(
            "mez-retained-overlay-pause-{:032x}",
            rand::random::<u128>()
        )));
        std::fs::create_dir(&root.0).unwrap();
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        service.set_pane_current_working_directory("%1", root.0.clone());
        let primary = service
            .attach_primary(
                "retained-overlay-pause",
                true,
                Size::new(160, 24).unwrap(),
                10,
            )
            .unwrap();
        service
            .session_mut_for_tests()
            .set_pane_live_state("%1", false)
            .unwrap();
        let conversation = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        service
            .ensure_runtime_message_identity("agent-%1", None, "agent", &[], 10)
            .unwrap();
        let epoch = service.agent_compaction_epoch("%1");
        service
            .queue_agent_compaction_steering(
                "%1",
                primary.clone(),
                conversation,
                epoch,
                "retained original".into(),
                "retained original".into(),
            )
            .unwrap();
        let original = service.steering_presentation_receipts("%1").unwrap();
        let (_handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let workers = actor.retain_history_workers_for_tests();
        let (started, release) = workers.hold_next_overlay();
        assert!(
            actor
                .service
                .resume_agent_compaction_steering("%1")
                .unwrap()
        );
        actor.dispatch_pending_agent_prompt_history();
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let committed = if commit_first {
            release.notify_one();
            Some(next_completion(&mut actor).await)
        } else {
            None
        };

        let target = actor
            .service
            .capture_agent_lifecycle_target(&primary, "%1")
            .unwrap();
        let pause = actor
            .service
            .pause_agent_lifecycle_target(&primary, &target)
            .unwrap();
        assert!(
            actor
                .service
                .resume_agent_lifecycle_target(&primary, &target, pause)
                .unwrap()
        );
        let completion = if let Some(completion) = committed {
            completion
        } else {
            release.notify_one();
            next_completion(&mut actor).await
        };
        assert!(matches!(
            &completion,
            AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation { dispatch, outcome, .. }
                if outcome.is_ok() && dispatch.worker_receipt.is_some() == commit_first
        ));
        Box::pin(actor.handle_request(completion)).await;
        assert!(!actor.service.agent_command_is_active("%1"));
        assert!(
            actor
                .service
                .take_pending_agent_history_preparations()
                .is_empty()
        );
        assert!(actor.service.agent_turn_ledger().turns().is_empty());
        let settled = actor.service.steering_presentation_receipts("%1").unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].id, original[0].id);
        assert_eq!(
            settled[0].status,
            mez_agent::transcript::SteeringRecoveryStatus::NotSent
        );
        drop(actor);
        assert_eq!(workers.join().await.unwrap(), 1);
    }
}

/// Deliver the original worker result with another pane's accepted overlay
/// still queued. Only the matching history stage may leave the actor.
#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_leaves_sibling_preparation_queued() {
    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-prompt-overlay-sibling-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir(&root.0).unwrap();
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary("overlay-sibling", true, Size::new(160, 24).unwrap(), 10)
        .unwrap();
    let sibling = service
        .session_mut_for_tests()
        .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
        .unwrap();
    for pane in ["%1", sibling.as_str()] {
        service.set_pane_current_working_directory(pane, root.0.clone());
        service
            .agent_shell_store_mut()
            .enter_or_resume(pane)
            .unwrap();
    }
    service
        .session_mut_for_tests()
        .select_pane(&primary, "%1")
        .unwrap();
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    actor
        .service
        .execute_agent_shell_control_command(&primary, "original pane prompt")
        .unwrap();
    actor.dispatch_pending_agent_prompt_history();
    let overlay = next_completion(&mut actor).await;
    assert!(matches!(
        &overlay,
        AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation { dispatch, outcome, .. }
            if dispatch.pane_id == "%1" && outcome.is_ok()
    ));

    actor
        .service
        .session_mut_for_tests()
        .select_pane(&primary, sibling.as_str())
        .unwrap();
    actor
        .service
        .execute_agent_shell_control_command(&primary, "sibling pane prompt")
        .unwrap();
    Box::pin(actor.handle_request(overlay)).await;
    let queued = actor.service.take_pending_agent_history_preparations();
    assert!(matches!(
        queued.as_slice(),
        [crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(dispatch)]
            if dispatch.pane_id == sibling.as_str() && dispatch.prompt == "sibling pane prompt"
    ));
    assert!(matches!(
        next_completion(&mut actor).await,
        AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation { dispatch, .. }
            if dispatch.pane_id == "%1" && dispatch.prompt == "original pane prompt"
    ));
    drop(queued);
    drop(actor);
    assert_eq!(workers.join().await.unwrap(), 2);
}

/// An unobserved disk edit still refuses the worker result before history.
#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_refuses_unobserved_edit() {
    assert_prompt_overlay_refuses_disk_change(Some(7), OverlayMutation::Write(9)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_refuses_unobserved_creation() {
    assert_prompt_overlay_refuses_disk_change(None, OverlayMutation::Write(9)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_refuses_unobserved_removal() {
    assert_prompt_overlay_refuses_disk_change(Some(7), OverlayMutation::Remove).await;
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_refuses_unreadable_source() {
    assert_prompt_overlay_refuses_disk_change(Some(7), OverlayMutation::SymlinkLoop).await;
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_refuses_same_bytes_at_retargeted_alias() {
    assert_prompt_overlay_refuses_disk_change(Some(7), OverlayMutation::RetargetAlias).await;
}

enum OverlayMutation {
    Write(u32),
    Remove,
    SymlinkLoop,
    RetargetAlias,
}

async fn assert_prompt_overlay_refuses_disk_change(
    before_lines: Option<u32>,
    mutation: OverlayMutation,
) {
    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-prompt-overlay-handoff-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let path = root.0.join(".mezzanine/config.toml");
    let config = |lines| {
        format!(
            "version = {}\n[history]\nlines = {lines}\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION,
        )
    };
    if let Some(lines) = before_lines {
        if matches!(mutation, OverlayMutation::RetargetAlias) {
            for name in ["first.toml", "second.toml"] {
                std::fs::write(root.0.join(".mezzanine").join(name), config(lines)).unwrap();
            }
            std::os::unix::fs::symlink("first.toml", &path).unwrap();
        } else {
            std::fs::write(&path, config(lines)).unwrap();
        }
    }
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary("overlay-primary", true, Size::new(160, 24).unwrap(), 10)
        .unwrap();
    service.set_pane_current_working_directory("%1", root.0.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let before = actor.service.config_layers().to_vec();
    let response = actor
        .service
        .execute_agent_shell_control_command(&primary, "stale overlay prompt")
        .unwrap();
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["kind"], "mutated");
    assert_eq!(response["command"], "prompt");
    assert!(response["turn"].is_null());
    let mut queued = actor.service.take_pending_agent_history_preparations();
    assert_eq!(queued.len(), 1);
    let crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(mut dispatch) =
        queued.remove(0)
    else {
        panic!("prompt must enter the overlay stage before history");
    };
    assert!(
        actor
            .service
            .claim_agent_prompt_overlay_preparation(&dispatch)
    );
    let work = dispatch.work.take().unwrap();
    let prepared = tokio::task::spawn_blocking(move || work.execute()).await;
    let outcome = prepared.unwrap();
    assert!(outcome.is_ok());
    let diagnostic = match mutation {
        OverlayMutation::Write(lines) => {
            std::fs::write(&path, config(lines)).unwrap();
            "project overlays changed during prompt preparation"
        }
        OverlayMutation::Remove => {
            std::fs::remove_file(&path).unwrap();
            "project overlays changed during prompt preparation"
        }
        OverlayMutation::SymlinkLoop => {
            // Unlike chmod, a lookup loop fails even when tests run as root.
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("config.toml", &path).unwrap();
            "inspect project overlay"
        }
        OverlayMutation::RetargetAlias => {
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("second.toml", &path).unwrap();
            "project overlays changed during prompt preparation"
        }
    };
    let workers = actor.retain_history_workers_for_tests();
    let outcome = tokio::task::spawn_blocking(move || {
        outcome.map(|prepared| prepared.observe_for_adoption())
    })
    .await
    .unwrap();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation {
            dispatch,
            outcome: Box::new(outcome),
            worker_elapsed_ms: None,
        }),
    )
    .await;
    assert!(
        actor
            .service
            .pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join(" ")
            .contains(diagnostic)
    );
    assert_eq!(actor.service.config_layers(), before);
    assert!(!actor.service.agent_command_is_active("%1"));
    assert!(actor.service.agent_turn_ledger().turns().is_empty());
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
    assert!(
        actor
            .service
            .take_pending_agent_history_preparations()
            .is_empty()
    );
    drop(actor);
    assert_eq!(workers.join().await.unwrap(), 0);
}

/// Unchanged disk bytes must not turn a failed policy installation into a
/// successful prompt preflight. Recovery requires an actual successful apply.
#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_rechecks_failed_install_on_retry() {
    assert_failed_overlay_install_is_retryable(false).await;
}

/// A persisted grant may arrive while the prompt worker still holds the
/// pending overlay. Neither a repeated grant nor unchanged bytes prove apply.
#[tokio::test(flavor = "current_thread")]
async fn prompt_overlay_completion_rechecks_failed_trust_apply_on_retry() {
    assert_failed_overlay_install_is_retryable(true).await;
}

async fn assert_failed_overlay_install_is_retryable(grant_during_preparation: bool) {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-prompt-overlay-install-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    std::fs::create_dir_all(root.0.join(".mezzanine")).unwrap();
    let submit_hook = if grant_during_preparation {
        "\n[hooks.overlay-guard]\nevent = \"user_prompt_submit\"\nprogram = \"/bin/false\"\non_failure = \"block\"\n"
    } else {
        ""
    };
    std::fs::write(
        root.0.join(".mezzanine/config.toml"),
        format!(
            "version = {}\n[history]\nlines = 7\n{submit_hook}",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    let mut trust = ProjectTrustStore::default();
    let trust_path = root.0.join("trust.json");
    if grant_during_preparation {
        trust.save_to_file(&trust_path).unwrap();
    } else {
        trust
            .decide(root.0.clone(), TrustDecision::Trusted, None)
            .unwrap();
    }
    let transcript_root = root.0.join("transcripts");
    let store = crate::storage::transcript::AgentTranscriptStore::new(transcript_root.clone());
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    service.set_agent_transcript_store(store);
    service.set_project_trust_store(
        trust.clone(),
        grant_during_preparation.then(|| trust_path.clone()),
    );
    service.set_pane_current_working_directory("%1", root.0.clone());
    if grant_during_preparation {
        service
            .refresh_project_config_layers_for_pane("%1")
            .unwrap();
    }
    let primary = service
        .attach_primary(
            "overlay-install-primary",
            true,
            Size::new(160, 24).unwrap(),
            10,
        )
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let before = actor.service.config_layers().to_vec();
    let previous_limit = actor.service.terminal_history_limit();
    assert_ne!(previous_limit, 7);

    let failures: &[bool] = if grant_during_preparation {
        &[true, true, false, false]
    } else {
        &[true, true, false]
    };
    for (attempt, &fail) in failures.iter().enumerate() {
        actor
            .service
            .execute_agent_shell_control_command(&primary, "check overlay policy")
            .unwrap();
        let mut queued = actor.service.take_pending_agent_history_preparations();
        assert_eq!(queued.len(), 1);
        let crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(mut dispatch) =
            queued.remove(0)
        else {
            panic!("prompt must enter overlay preparation first");
        };
        assert!(
            actor
                .service
                .claim_agent_prompt_overlay_preparation(&dispatch)
        );
        let work = dispatch.work.take().unwrap();
        let outcome = tokio::task::spawn_blocking(move || work.execute())
            .await
            .unwrap();
        assert!(outcome.is_ok());
        // Refuse the worker's outgoing catalog observation before any
        // metadata checkpoint can be queued by the actor.
        let metadata = transcript_root
            .join(&dispatch.conversation_id)
            .join("metadata.json");
        if fail {
            std::fs::create_dir_all(metadata.parent().unwrap()).unwrap();
            std::fs::write(&metadata, "not conversation metadata").unwrap();
        } else if attempt == 2 {
            std::fs::remove_file(&metadata).unwrap();
        }
        if grant_during_preparation && attempt == 0 {
            trust
                .decide(root.0.clone(), TrustDecision::Trusted, None)
                .unwrap();
            trust.save_to_file(&trust_path).unwrap();
        }
        let outcome = tokio::task::spawn_blocking(move || {
            outcome.map(|prepared| prepared.observe_for_adoption())
        })
        .await
        .unwrap();
        let result = actor
            .service
            .complete_agent_prompt_overlay_preparation(*dispatch, outcome);
        if fail {
            let error = result.expect_err("failed catalog read must refuse this prompt");
            assert!(
                error
                    .message()
                    .contains("conversation metadata decode failed"),
                "{error}"
            );
            if !grant_during_preparation {
                assert_eq!(actor.service.config_layers(), before);
            }
            assert_eq!(actor.service.terminal_history_limit(), previous_limit);
            assert!(!actor.service.agent_command_is_active("%1"));
            assert!(
                actor
                    .service
                    .take_pending_agent_history_preparations()
                    .is_empty()
            );
        } else if grant_during_preparation {
            assert_eq!(actor.service.terminal_history_limit(), 7);
            let error = result.expect_err("neither reconciliation nor the hook admits this prompt");
            let expected = if attempt == 2 {
                "prompt overlay preparation is stale"
            } else {
                "blocking program hook `overlay-guard`"
            };
            assert!(error.message().contains(expected), "{error}");
            assert!(!actor.service.agent_command_is_active("%1"));
            assert!(
                actor
                    .service
                    .take_pending_agent_history_preparations()
                    .is_empty()
            );
        } else {
            assert!(result.unwrap());
            assert_eq!(actor.service.terminal_history_limit(), 7);
            assert_eq!(
                actor
                    .service
                    .take_pending_agent_prompt_history_for_tests()
                    .len(),
                1
            );
        }
        assert!(actor.service.pending_agent_provider_tasks().is_empty());
    }
}

/// Prepares a genuinely admitted history claim, then fills the existing finite
/// reserve. The immutable history work is executed by each test, never forged.
fn history_at_capacity() -> (
    FixtureRoot,
    AsyncRuntimeSessionActor,
    ClientId,
    crate::runtime::RuntimeAgentPromptHistoryDispatch,
) {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-completion-handoff-{:032x}",
        rand::random::<u128>()
    )));
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    service.set_config_root(root.0.clone());
    service.set_agent_transcript_store(crate::storage::transcript::AgentTranscriptStore::new(
        root.0.join("transcripts"),
    ));
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root.0),
    ));
    service.replace_config_layers(vec![ConfigLayer {
        name: "completion-handoff".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: "[agents]\ndefault_provider=\"runtime-batch\"\ndefault_model_profile=\"default\"\nshell_mode=\"pane\"\n[providers.runtime-batch]\nkind=\"openai-compatible\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[\"test\"]\ndefault_model=\"test\"\n[model_profiles.default]\nprovider=\"runtime-batch\"\nmodel=\"test\"\ncontext_window_tokens=128000\n[permissions]\nsandbox=\"policy-only\"\n".into(),
    }]).unwrap();
    let primary = service
        .attach_primary("completion-primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(
        service,
        AsyncRuntimeActorConfig {
            side_effect_buffer: 1,
            ..Default::default()
        },
    )
    .unwrap();
    actor.drain_runtime_side_effects(64).unwrap();
    actor.drain_timer_side_effects(64).unwrap();
    actor.drain_persistence_side_effects(64).unwrap();
    actor
        .service
        .begin_agent_prompt_history_preparation(
            primary.clone(),
            "%1",
            "retain accepted completion dispatch",
        )
        .unwrap();
    let dispatch = actor
        .service
        .take_pending_agent_prompt_history_for_tests()
        .remove(0);
    assert!(
        actor
            .service
            .claim_agent_prompt_history_preparation(&dispatch)
    );
    let capacity = 1 + actor.committed_side_effect_overshoot();
    actor
        .admit_committed_side_effects(
            (0..capacity)
                .map(|index| RuntimeSideEffect::ScheduleTimer {
                    key: RuntimeTimerKey::new(
                        RuntimeTimerKind::PanePipeHealth,
                        format!("occupied-{index}"),
                        1,
                    ),
                    delay_ms: 25,
                })
                .collect(),
        )
        .unwrap();
    (root, actor, primary, dispatch)
}

/// Adopt actual prepared history through the ordinary completion handler while
/// no transient slot is free. The resulting real provider task must retain its
/// exact source and become offered once after finite backlog drain, without a
/// second prompt, history read, provider poll or artificial task insertion.
#[tokio::test(flavor = "current_thread")]
async fn accepted_history_completion_recovers_new_provider_source() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(history.is_ok());
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch,
            history,
            worker_elapsed_ms: None,
        }),
    )
    .await;
    let task = actor.service.pending_agent_provider_tasks().remove(0);
    let conversation = actor
        .service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let title = actor
        .service
        .pending_agent_session_title_dispatch_id(&conversation)
        .unwrap()
        .to_string();
    assert!(
        actor
            .refused_dispatch_sources
            .contains(&SourceDispatch::Provider(task.turn_id.clone()))
    );
    actor.drain_timer_side_effects(64).unwrap();
    let offered = actor
        .drain_agent_provider_dispatch_side_effects(64)
        .unwrap();
    assert!(
        matches!(offered.as_slice(), [RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }, RuntimeSideEffect::DispatchAgentSessionTitle { conversation_id, dispatch_id }] if turn_id == &task.turn_id && conversation_id == &conversation && dispatch_id == &title),
        "{offered:?}"
    );
    assert!(
        actor
            .drain_agent_provider_dispatch_side_effects(64)
            .unwrap()
            .is_empty()
    );
    assert!(actor.provider_dispatch_is_already_queued(&task.turn_id));
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    actor.service.cancel_agent_session_title_task(&conversation);
}

/// A title ready before history adoption is an ordinary producer, not part of
/// the completion's transfer. Strict refusal must not be upgraded to committed
/// recovery merely because a new provider becomes ready in the same pane.
#[tokio::test(flavor = "current_thread")]
async fn accepted_history_completion_excludes_previously_ready_sources() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    let conversation = dispatch.conversation_id.clone();
    actor
        .service
        .schedule_runtime_agent_session_title(
            &conversation,
            Some("Preserve ordinary title scheduling."),
        )
        .unwrap();
    let title = actor
        .service
        .pending_agent_session_title_dispatch_id(&conversation)
        .unwrap()
        .to_string();
    let effects = actor.pending_provider_dispatch_side_effects().unwrap();
    assert_eq!(effects.len(), 1);
    assert!(actor.queue_runtime_side_effects(effects).is_err());
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch,
            history,
            worker_elapsed_ms: None,
        }),
    )
    .await;
    let task = actor.service.pending_agent_provider_tasks().remove(0);
    assert_eq!(
        actor
            .refused_dispatch_sources
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec![SourceDispatch::Provider(task.turn_id.clone())]
    );
    actor.drain_timer_side_effects(64).unwrap();
    assert!(
        matches!(actor.drain_agent_provider_dispatch_side_effects(64).unwrap().as_slice(), [RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }] if turn_id == &task.turn_id)
    );
    assert!(
        matches!(actor.pending_provider_dispatch_side_effects().unwrap().as_slice(), [RuntimeSideEffect::DispatchAgentSessionTitle { dispatch_id, .. }] if dispatch_id == &title)
    );
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    actor.service.cancel_agent_session_title_task(&conversation);
}

/// A history read failure creates no provider or title authority. Retire the
/// command through the real handler, then free pressure and require no phantom
/// dispatch. Error paint is not successful prompt adoption or inference.
#[tokio::test(flavor = "current_thread")]
async fn accepted_history_completion_failure_does_not_invent_sources() {
    let (_root, mut actor, _primary, dispatch) = history_at_capacity();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch,
            history: Err(crate::MezError::invalid_state(
                "generated immutable history failure",
            )),
            worker_elapsed_ms: None,
        }),
    )
    .await;
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
    assert!(actor.refused_dispatch_sources.is_empty());
    actor.drain_timer_side_effects(64).unwrap();
    assert!(
        actor
            .drain_agent_provider_dispatch_side_effects(64)
            .unwrap()
            .is_empty()
    );
}

/// A replacement primary cannot adopt a prompt whose submitter detached
/// while the original prompt still owned the history worker.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_prompt_history_refuses_detached_submission_owner() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(history.is_ok());
    actor
        .service
        .detach_primary(&primary, Size::new(80, 24).unwrap())
        .unwrap();
    let replacement = actor
        .service
        .attach_primary(
            "completion-replacement",
            true,
            Size::new(80, 24).unwrap(),
            10,
        )
        .unwrap();
    assert_ne!(replacement, primary);
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch,
            history,
            worker_elapsed_ms: None,
        }),
    )
    .await;
    assert!(!actor.service.agent_command_is_active("%1"));
    assert!(actor.service.agent_turn_ledger().turns().is_empty());
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
    assert!(actor.refused_dispatch_sources.is_empty());
}

/// A conversation rebind invalidates an actual history claim. Its first stale
/// completion retires that claim; a repeated old callback cannot affect the
/// replacement. Only the replacement's completion may transfer a new turn.
#[tokio::test(flavor = "current_thread")]
async fn accepted_history_completion_stale_callback_preserves_replacement() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    actor
        .service
        .agent_shell_store_mut()
        .bind_conversation("%1", "replacement-history", 0)
        .unwrap();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch: dispatch.clone(),
            history: history.clone(),
            worker_elapsed_ms: None,
        }),
    )
    .await;
    actor
        .service
        .begin_agent_prompt_history_preparation(primary.clone(), "%1", "new exact history owner")
        .unwrap();
    let replacement = actor
        .service
        .take_pending_agent_prompt_history_for_tests()
        .remove(0);
    assert_ne!(dispatch.claim_generation, replacement.claim_generation);
    assert_ne!(dispatch.conversation_id, replacement.conversation_id);
    assert!(
        actor
            .service
            .claim_agent_prompt_history_preparation(&replacement)
    );
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch,
            history,
            worker_elapsed_ms: None,
        }),
    )
    .await;
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
    assert!(actor.refused_dispatch_sources.is_empty());
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(replacement.history_work.clone());
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch: replacement,
            history,
            worker_elapsed_ms: None,
        }),
    )
    .await;
    let task = actor.service.pending_agent_provider_tasks().remove(0);
    assert!(
        actor
            .refused_dispatch_sources
            .contains(&SourceDispatch::Provider(task.turn_id.clone()))
    );
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
}

/// With actual spare reserve, accepted completion must queue its new dispatch
/// immediately. A duplicate callback cannot create another turn or descriptor;
/// ordinary worker preparation and mandatory execution leases remain separate.
#[tokio::test(flavor = "current_thread")]
async fn accepted_history_completion_available_capacity_and_duplicate_are_exact() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    actor.drain_timer_side_effects(64).unwrap();
    let duplicate = dispatch.clone();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch,
            history: history.clone(),
            worker_elapsed_ms: None,
        }),
    )
    .await;
    let task = actor.service.pending_agent_provider_tasks().remove(0);
    assert!(actor.provider_dispatch_is_already_queued(&task.turn_id));
    assert!(actor.refused_dispatch_sources.is_empty());
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
            dispatch: duplicate,
            history,
            worker_elapsed_ms: None,
        }),
    )
    .await;
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    let effects = actor
        .drain_agent_provider_dispatch_side_effects(64)
        .unwrap();
    assert_eq!(effects.iter().filter(|effect| matches!(effect, RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } if turn_id == &task.turn_id)).count(), 1);
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
}

/// Collects only an actual worker's bounded-ingress completion, with a
/// registered notifier and finite outer watchdog rather than polling or sleeps.
pub(super) async fn next_completion(actor: &mut AsyncRuntimeSessionActor) -> AsyncRuntimeRequest {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let notify = actor.request_ingress_notify.clone();
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let request = {
                let mut ingress = actor.request_ingress.lock().unwrap();
                ingress
                    .normal_requests
                    .pop_front()
                    .or_else(|| ingress.maintenance_requests.pop_front())
                    .or_else(|| ingress.urgent_requests.pop_front())
                    .or_else(|| ingress.interactive_requests.pop_front())
            };
            if let Some(request) = request {
                break request.envelope.request;
            }
            notified.await;
        }
    })
    .await
    .unwrap()
}

/// A receipt worker's closed signal must not authorize admission in its lane.
/// Exercise the real dependent workers, including a successor to a refusal.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_keeps_missing_predecessor_fenced() {
    use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-receipt-predecessor-{:032x}",
        rand::random::<u128>()
    )));
    let store = AgentTranscriptStore::new(&root.0);
    let effect = |conversation: &str| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(conversation).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
            conversation_id: conversation.into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-original".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "generated receipt".into(),
        }])
        .unwrap(),
    };
    let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let (_, predecessor) = actor
        .transcript_receipt_frontier
        .admit(&[(0, effect("missing-predecessor"))]);
    drop(predecessor);

    for (conversation, expected) in [
        ("missing-predecessor", false),
        ("missing-predecessor", false),
        ("independent-receipt", true),
    ] {
        let previous_id = actor.side_effect_routes.next_transcript_claim_id();
        actor
            .side_effect_routes
            .push_persistence(effect(conversation));
        assert!(
            actor
                .start_transcript_receipt_admission(previous_id, TranscriptReceiptReply::Startup)
                .is_none()
        );
        let completion = next_completion(&mut actor).await;
        let AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } = &completion else {
            panic!("expected receipt worker completion");
        };
        let [(id, result)] = results.as_slice() else {
            panic!("expected exactly one receipt result");
        };
        assert_eq!(*id, actor.side_effect_routes.next_transcript_claim_id());
        assert_eq!(result.is_ok(), expected, "{result:?}");
        Box::pin(actor.handle_request(completion)).await;
    }
    actor.join_transcript_receipt_workers(true).await;
    let pending = store.pending_append_receipts().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0][0].conversation_id, "independent-receipt");
}

/// Split workers must account for their own claim, not another member of the
/// same producer group, and report one reply only after both results arrive.
#[tokio::test(flavor = "current_thread")]
async fn mixed_receipt_admission_rejects_cross_claim_and_duplicate_callbacks() {
    use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = FixtureRoot(
        std::env::temp_dir().join(format!("mez-receipt-group-{:032x}", rand::random::<u128>())),
    );
    std::fs::create_dir(&root.0).unwrap();
    let store = AgentTranscriptStore::new(&root.0);
    let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let effects = ["group-a", "group-b"]
        .into_iter()
        .map(|conversation| RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: store.transcript_path(conversation).unwrap(),
            batch: TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
                conversation_id: conversation.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-original".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated receipt".into(),
            }])
            .unwrap(),
        })
        .collect();
    let (send, mut receive) = tokio::sync::oneshot::channel();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::QueueRuntimeSideEffects {
            side_effects: effects,
            reply: send,
        }),
    )
    .await;

    let first = next_completion(&mut actor).await;
    let second = next_completion(&mut actor).await;
    let AsyncRuntimeRequest::CompleteTranscriptReceipts {
        results,
        dispatch,
        reply: TranscriptReceiptReply::Group(group),
        ..
    } = &first
    else {
        panic!("expected split receipt completion");
    };
    let [(first_id, Ok(Some(receipt)))] = results.as_slice() else {
        panic!("expected one successful receipt");
    };
    let AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } = &second else {
        panic!("expected sibling receipt completion");
    };
    let [(second_id, Ok(Some(_)))] = results.as_slice() else {
        panic!("expected one successful sibling receipt");
    };
    assert_ne!(first_id, second_id);
    let from_first_worker = |id| AsyncRuntimeRequest::CompleteTranscriptReceipts {
        results: vec![(id, Ok(Some(receipt.clone())))],
        dispatch: dispatch.clone(),
        elapsed_ms: None,
        reply: TranscriptReceiptReply::Group(group.clone()),
    };
    let duplicate = from_first_worker(*first_id);
    Box::pin(actor.handle_request(from_first_worker(*second_id))).await;
    assert_eq!(group.lock().unwrap().remaining.len(), 2);
    Box::pin(actor.handle_request(first)).await;
    Box::pin(actor.handle_request(duplicate)).await;
    assert!(matches!(
        receive.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    Box::pin(actor.handle_request(second)).await;
    assert_eq!(receive.try_recv().unwrap().unwrap(), 2);
    actor.join_transcript_receipt_workers(true).await;
    assert_eq!(store.pending_append_receipts().unwrap().len(), 2);
}

/// Receipt refusal order is submission order, not worker completion order.
#[tokio::test(flavor = "current_thread")]
async fn mixed_receipt_admission_reports_first_refusal_after_all_results() {
    use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-receipt-group-refusal-{:032x}",
        rand::random::<u128>()
    )));
    std::fs::create_dir(&root.0).unwrap();
    let store = AgentTranscriptStore::new(&root.0);
    let original = TranscriptEntry {
        conversation_id: "group-first".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-original".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "durable row".into(),
    };
    store.append_many(std::slice::from_ref(&original)).unwrap();
    // The second lane has a different cause: its conversation directory is
    // an ordinary file, so it must refuse before it can open the destination.
    std::fs::write(root.0.join("group-second"), b"not a directory").unwrap();
    let side_effects = [
        TranscriptEntry {
            created_at_unix_seconds: 2,
            ..original.clone()
        },
        TranscriptEntry {
            conversation_id: "group-second".into(),
            ..original.clone()
        },
    ]
    .into_iter()
    .map(|row| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&row.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![row]).unwrap(),
    })
    .collect();
    let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let (reply, mut receive) = tokio::sync::oneshot::channel();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::QueueRuntimeSideEffects {
            side_effects,
            reply,
        }),
    )
    .await;

    let mut completions = Vec::new();
    for _ in 0..2 {
        let completion = next_completion(&mut actor).await;
        let AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } = &completion else {
            panic!("expected a split receipt completion");
        };
        let [(id, Err(error))] = results.as_slice() else {
            panic!("expected a real store refusal");
        };
        completions.push((*id, error.clone(), completion));
    }
    completions.sort_unstable_by_key(|(id, ..)| *id);
    let (_, later_error, later) = completions.pop().unwrap();
    let (_, earlier_error, earlier) = completions.pop().unwrap();
    assert!(earlier_error.is_verified_transcript_receipt_overlap_mismatch());
    assert_ne!(later_error.message(), earlier_error.message());
    Box::pin(actor.handle_request(later)).await;
    assert!(matches!(
        receive.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    Box::pin(actor.handle_request(earlier)).await;
    let error = receive.try_recv().unwrap().unwrap_err();
    assert_eq!(error.message(), earlier_error.message());
    assert!(error.is_verified_transcript_receipt_overlap_mismatch());
    actor.join_transcript_receipt_workers(true).await;
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert_eq!(
        store.inspect(&original.conversation_id).unwrap(),
        [original]
    );
}

/// A real fresh receipt refusal retains typed evidence after dispatch validation,
/// without publishing a receipt or releasing the original writer fence.
#[tokio::test(flavor = "current_thread")]
async fn fresh_receipt_overlap_reports_only_authenticated_worker_evidence() {
    use crate::protocol::event::EventAudience;
    use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    use std::{fs, sync::Arc};

    let root = FixtureRoot(std::env::temp_dir().join(format!(
        "mez-receipt-overlap-{:032x}",
        rand::random::<u128>()
    )));
    fs::create_dir(&root.0).unwrap();
    let store = AgentTranscriptStore::new(&root.0);
    let row = TranscriptEntry {
        conversation_id: "receipt-overlap".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::Tool,
        turn_id: "turn-original".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "durable row".into(),
    };
    store.append_many(std::slice::from_ref(&row)).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let before = fs::read(&path).unwrap();
    let batch = TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
        created_at_unix_seconds: 2,
        ..row
    }])
    .unwrap();
    let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let (_handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let previous_id = actor.side_effect_routes.next_transcript_claim_id();
    actor
        .side_effect_routes
        .push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: path.clone(),
            batch: batch.clone(),
        });
    let id = actor.side_effect_routes.next_transcript_claim_id();
    assert!(
        actor
            .start_transcript_receipt_admission(previous_id, TranscriptReceiptReply::Startup)
            .is_none()
    );
    let completion = next_completion(&mut actor).await;
    let AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } = &completion else {
        panic!("expected real receipt worker completion");
    };
    let [(failed_id, Err(error))] = results.as_slice() else {
        panic!("expected one failed receipt: {results:?}");
    };
    assert_eq!(*failed_id, id);
    assert!(error.is_verified_transcript_receipt_overlap_mismatch());
    assert!(!error.is_verified_transcript_prefix_mismatch());
    assert_eq!(
        error.transcript_receipt_overlap_observations(),
        Some((true, false))
    );

    let diagnostics = |actor: &AsyncRuntimeSessionActor| {
        actor
            .service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::AllPrimaries)
            .iter()
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
            .filter(|event| event["kind"] == "transcript_receipt_admission_failed")
            .collect::<Vec<_>>()
    };
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteTranscriptReceipts {
            results: results.clone(),
            dispatch: Some(Arc::new(())),
            elapsed_ms: Some((1, 1)),
            reply: TranscriptReceiptReply::Startup,
        }),
    )
    .await;
    assert_eq!(
        actor
            .side_effect_routes
            .held_transcript_receipt_for_tests(id, &path),
        Some((&batch, false))
    );
    assert_eq!(
        diagnostics(&actor),
        [serde_json::json!({
            "kind": "transcript_receipt_admission_failed",
            "error_kind": "InvalidState",
        })]
    );

    let phases = [
        crate::host::async_runtime::AsyncRuntimeLatencyPhase::TranscriptReceiptDependencyWait,
        crate::host::async_runtime::AsyncRuntimeLatencyPhase::TranscriptReceiptBlocking,
    ];
    for phase in phases {
        assert_eq!(actor.metrics.phase_latency(phase).observations, 0);
    }
    Box::pin(actor.handle_request(completion)).await;
    for phase in phases {
        assert_eq!(actor.metrics.phase_latency(phase).observations, 1);
    }
    assert_eq!(
        actor
            .side_effect_routes
            .held_transcript_receipt_for_tests(id, &path),
        Some((&batch, true))
    );
    assert_eq!(
        diagnostics(&actor).last().unwrap(),
        &serde_json::json!({
            "kind": "transcript_receipt_admission_failed",
            "error_kind": "Conflict",
            "verified_overlap_mismatch": true,
            "receipt_artifacts_observed_absent": true,
            "recovered_prior_history": false,
            "first_service_admission": true,
        })
    );
    let (reply, recovered) = tokio::sync::oneshot::channel();
    Box::pin(actor.handle_request(AsyncRuntimeRequest::RecoverClaimedTranscripts { reply })).await;
    let completion = next_completion(&mut actor).await;
    Box::pin(actor.handle_request(completion)).await;
    assert_eq!(recovered.await.unwrap().unwrap(), 0);
    assert_eq!(
        diagnostics(&actor).last().unwrap(),
        &serde_json::json!({
            "kind": "transcript_receipt_admission_failed",
            "error_kind": "Conflict",
            "verified_overlap_mismatch": true,
            "receipt_artifacts_observed_absent": true,
            "recovered_prior_history": false,
            "first_service_admission": false,
        })
    );
    assert_eq!(
        actor
            .side_effect_routes
            .held_transcript_receipt_for_tests(id, &path),
        Some((&batch, true))
    );
    assert!(actor.drain_persistence_claims(64).unwrap().is_empty());
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert_eq!(fs::read(path).unwrap(), before);
}

/// A completed MCP exchange must not be repeated to recover its archive receipt.
#[test]
fn ordinary_mcp_completion_recovers_original_archive_receipt() {
    run_mcp_receipt_case(false, McpAppendFault::None);
}

/// A receipt admitted in the external callback can belong to a different
/// conversation. The callback must not report that failure as local MCP
/// settlement; the original archive is enrolled by later checked bookkeeping.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_mcp_reply_preserves_independent_receipt_failure() {
    Box::pin(qualify_independent_receipt_failure()).await;
}

async fn qualify_independent_receipt_failure() {
    use crate::runtime::{claim_counted_mcp_archive_fixture, execute_counted_fixture_call};
    use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    use std::fs;

    let (root, service, dispatch) = Box::pin(claim_counted_mcp_archive_fixture()).await;
    let root = FixtureRoot(root);
    let original_store = service.agent_transcript_store().unwrap().clone();
    let turn = dispatch.turn.clone();
    let original_path = original_store
        .transcript_path(&turn.conversation_id)
        .unwrap();
    let original_prefix = fs::read(&original_path).unwrap();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    let exercise = std::panic::AssertUnwindSafe(tokio::time::timeout(
        std::time::Duration::from_secs(12),
        Box::pin(async {
            settle_receipt_prerequisite_writes(&mut actor, &turn.conversation_id).await;
            let outcome = execute_counted_fixture_call(dispatch).await;
            let result = outcome.result.as_ref().unwrap().clone();
            assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
            let independent_root = root.0.join("independent-transcripts");
            let store = AgentTranscriptStore::new(independent_root.clone());
            let conversation_id = "independent-receipt";
            let path = store.transcript_path(conversation_id).unwrap();
            let batch = TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
                conversation_id: conversation_id.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "independent-turn".into(),
                agent_id: "agent-%2".into(),
                pane_id: "%2".into(),
                content: "independent accepted transcript source".into(),
            }])
            .unwrap();
            actor
                .service
                .queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
                    path: path.clone(),
                    store: store.clone(),
                    batch: batch.clone(),
                });

            let (release, predecessor) = tokio::sync::oneshot::channel();
            actor.transcript_receipt_predecessor = Some(predecessor);
            let prior_id = actor.side_effect_routes.next_transcript_claim_id();
            let (reply, mut completed) = tokio::sync::oneshot::channel();
            Box::pin(
                actor.handle_request(AsyncRuntimeRequest::CompleteApprovedExternalAction {
                    outcome,
                    reply,
                }),
            )
            .await;
            assert!(matches!(
                completed.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            let id = actor.side_effect_routes.next_transcript_claim_id();
            assert!(id > prior_id);
            assert_eq!(
                actor
                    .side_effect_routes
                    .held_transcript_receipt_for_tests(id, &path),
                Some((&batch, false))
            );
            let directory = independent_root.join(".append-receipts");
            fs::create_dir_all(&directory).unwrap();
            let staging = directory.join(format!("{conversation_id}-{:020}-{id:020}.json.tmp", 1));
            fs::create_dir(&staging).unwrap();
            release.send(()).unwrap();

            // The checked bookkeeping worker and receipt worker can finish in either
            // order. Do not apply bookkeeping until the original callback has replied.
            let first = next_completion(&mut actor).await;
            let (receipt, checked) = if matches!(
                &first,
                AsyncRuntimeRequest::CompleteBookkeepingCandidate { .. }
            ) {
                (next_completion(&mut actor).await, Some(first))
            } else {
                (first, None)
            };
            assert!(
                matches!(&receipt, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, reply: TranscriptReceiptReply::ExternalAction(..), .. }
        if matches!(results.as_slice(), [(failed, Err(cause))] if *failed == id && cause.message() == "transcript receipt staging path is not a regular file"))
            );
            Box::pin(actor.handle_request(receipt)).await;
            let Err(error) = completed
                .try_recv()
                .expect("the receipt handler must send its reply before bookkeeping")
            else {
                panic!("independent receipt failure must remain an error");
            };
            assert_eq!(error.kind(), crate::MezErrorKind::InvalidState);
            assert_eq!(
                error.message(),
                "transcript receipt staging path is not a regular file"
            );
            assert_eq!(
                actor
                    .side_effect_routes
                    .held_transcript_receipt_for_tests(id, &path),
                Some((&batch, true))
            );
            assert!(!path.exists());
            assert_eq!(fs::read(&original_path).unwrap(), original_prefix);
            assert!(
                actor.service.agent_turn_executions()[&turn.turn_id]
                    .action_results
                    .contains(&result)
            );
            assert!(!actor.service.completion_admission_is_inhibited());
            let checked = match checked {
                Some(checked) => checked,
                None => next_completion(&mut actor).await,
            };
            assert!(
                matches!(checked, AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history }
        if work.candidate.turn.turn_id == turn.turn_id && history.is_ok())
            );
            assert_eq!(
                fs::read_to_string(root.0.join("calls"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }),
    ));
    let primary = futures_util::FutureExt::catch_unwind(exercise).await;
    let native = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        actor.service.terminate_all_pane_processes()
    }));
    drop(actor);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), workers.join()).await;
    // Report the original failure after attempting both independent cleanups.
    if !matches!(&primary, Ok(Ok(()))) {
        assert!(
            matches!(&native, Ok(Ok(_))),
            "native fixture cleanup also failed"
        );
        assert!(
            matches!(&joined, Ok(Ok(_))),
            "history worker cleanup also failed"
        );
    }
    match primary {
        Ok(result) => result.expect("independent receipt exercise must finish"),
        Err(payload) => std::panic::resume_unwind(payload),
    }
    native.unwrap().unwrap();
    assert_eq!(joined.unwrap().unwrap(), 2);
}

/// Recovery belongs to the original archive, not to the pane's current binding.
#[test]
fn ordinary_mcp_receipt_recovery_preserves_original_archive_after_rebind() {
    run_mcp_receipt_case(true, McpAppendFault::None);
}

/// A synced receipt must still fence inference through a failed physical append.
#[test]
fn ordinary_mcp_receipt_recovery_retries_the_original_physical_append() {
    run_mcp_receipt_case(false, McpAppendFault::BeforeWrite);
}

/// A durable prefix from the same writer dispatch is reconciled, not appended again.
#[test]
fn ordinary_mcp_receipt_recovery_reconciles_a_durable_partial_append() {
    run_mcp_receipt_case(false, McpAppendFault::AfterFirstRow);
}

/// Startup can recover the exact synced receipt without the original actor or
/// a repeat of the MCP exchange. This is disk recovery, not live continuation.
#[test]
fn ordinary_mcp_synced_receipt_survives_loss_of_actor_ownership() {
    run_mcp_receipt_case(false, McpAppendFault::ReopenBeforeWrite);
}

/// A persistent write fault must leave the original archive unavailable, not spin.
#[test]
fn ordinary_mcp_archive_stops_automatic_retries_after_exhaustion() {
    run_mcp_receipt_case(false, McpAppendFault::Persistent);
}

/// The first, storage-proven overlap refusal is local to the original archive.
#[test]
fn ordinary_mcp_refused_archive_does_not_stall_independent_append() {
    run_mcp_receipt_case(false, McpAppendFault::ReceiptOverlap);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpAppendFault {
    None,
    BeforeWrite,
    AfterFirstRow,
    ReopenBeforeWrite,
    Persistent,
    ReceiptOverlap,
}

fn run_mcp_receipt_case(rebind: bool, fault: McpAppendFault) {
    let mut body = heap_pinned_mcp_receipt_case(rebind, fault);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body.as_mut());
}

#[inline(never)]
fn heap_pinned_mcp_receipt_case(
    rebind: bool,
    fault: McpAppendFault,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(mcp_receipt_case(rebind, fault))
}

async fn restart_mcp_archive_session(
    session: mez_mux::session::Session,
    root: &std::path::Path,
    pane: &str,
    conversation: &str,
) {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    use crate::host::session::{
        SessionFactory, SessionFactoryRequest, SessionRuntimeConfig, SessionRuntimeStartup,
        SessionSocketPublication,
    };
    use std::time::Duration;

    let runtime = SessionFactory::create(SessionFactoryRequest {
        session,
        owner_uid: crate::runtime::current_effective_uid(),
        created_at_unix_seconds: 100,
        config: SessionRuntimeConfig {
            root: root.to_owned(),
            layers: vec![ConfigLayer {
                name: "mcp-restart-fixture".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nshell_mode = \"pane\"\n".into(),
            }],
        },
        sockets: SessionSocketPublication {
            control_path: root.join("restart.sock"),
            publish_control: false,
            message_path: None,
            event_path: None,
            publish_registry: false,
        },
        limits: Default::default(),
        startup: SessionRuntimeStartup::Initial {
            explicit_command: Some("cat >/dev/null".into()),
            start_directory: Some(root.to_owned()),
            environment: None,
        },
    })
    .await
    .expect("replacement session must start from the original archive");
    let handle = runtime.handle();
    let native = handle.native_retirement_owner();
    let run = Box::pin(runtime.run(Vec::new(), std::future::pending()));
    let (exit, shutdown) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            async move { Box::new(run.await) },
            handle.force_shutdown("MCP restart fixture complete"),
        )
    })
    .await
    .expect("replacement session must join");
    shutdown.unwrap();
    let exit = exit.as_ref().as_ref().unwrap();
    assert_eq!(native.outstanding(), 0);
    let binding = exit.service.agent_shell_store().get(pane).unwrap();
    assert_eq!(binding.session_id, conversation);
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
}

async fn probe_control_after_archive_refusal(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
) -> crate::Result<()> {
    use crate::control::{ControlConnectionState, decode_control_frame};
    use crate::host::async_runtime::{
        AsyncRuntimeControlConnectionConfig, serve_async_runtime_control_connection_loop,
    };
    use mez_client::control_exchange::{
        read_async_control_response_frames, write_async_control_body,
    };

    let (mut client, mut server) = tokio::net::UnixStream::pair()?;
    let config =
        AsyncRuntimeControlConnectionConfig::new(65536, crate::runtime::current_effective_uid())?;
    let mut connection = ControlConnectionState::new(true, true);
    let serve = serve_async_runtime_control_connection_loop(
        &mut server,
        handle,
        &mut connection,
        config,
        |served, _| served >= 2,
    );
    let probe = async move {
        for (id, request) in [
            (
                "init",
                r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"client_name":"mcp-overlap","requested_version":2,"requested_role":"primary","client":{"name":"mcp-overlap","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm"}},"authentication":{"mechanism":"peer_credentials"}}}"#,
            ),
            (
                "after",
                r#"{"jsonrpc":"2.0","id":"after","method":"session/get","params":{}}"#,
            ),
        ] {
            write_async_control_body(&mut client, request).await?;
            let bytes = read_async_control_response_frames(&mut client, 65536, 1).await?;
            let (body, _) = decode_control_frame(&bytes, 65536)?;
            let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(reply["id"], id);
            assert!(reply.get("result").is_some(), "{reply}");
        }
        Ok::<_, crate::MezError>(())
    };
    let (probe, served) = tokio::join!(Box::pin(probe), Box::pin(serve));
    probe?;
    assert_eq!(served?, 2);
    Ok(())
}

async fn mcp_receipt_case(rebind: bool, fault: McpAppendFault) {
    use crate::host::async_runtime::{
        AsyncRuntimeSideEffectServiceConfig, run_async_persistence_side_effect_service,
    };
    use crate::protocol::event::{EventAudience, EventKind};
    use crate::runtime::{claim_counted_mcp_archive_fixture, execute_counted_fixture_call};
    use mez_agent::transcript::{TranscriptContextEvent, TranscriptContextRecord, TranscriptRole};
    use std::{fs, time::Duration};

    let (root, mut service, dispatch) = Box::pin(claim_counted_mcp_archive_fixture()).await;
    let root = FixtureRoot(root);
    let store = service.agent_transcript_store().unwrap().clone();
    let store_root = store.root().to_owned();
    if fault == McpAppendFault::ReopenBeforeWrite {
        service.checkpoint_agent_session_metadata().unwrap();
    }
    let turn = dispatch.turn.clone();
    let cid = &turn.conversation_id;
    let path = store.transcript_path(cid).unwrap();
    let prefix = store.inspect(cid).unwrap();
    assert!(prefix.iter().any(|row| {
        row.role == TranscriptRole::System
            && row.turn_id == turn.turn_id
            && TranscriptContextRecord::from_transcript_content(&row.content).unwrap().is_some_and(|record| {
                matches!(record.event(), TranscriptContextEvent::TaskAdmission { content, .. } | TranscriptContextEvent::UserEvent { content, .. } if content == "call @fixture once")
            })
    }));
    let prefix_bytes = fs::read(&path).unwrap();
    let (policy, group) = service
        .completion_source_group_for_tests(&turn.turn_id)
        .unwrap();
    assert_eq!(policy, "original");

    let calls = || {
        fs::read_to_string(root.0.join("calls"))
            .unwrap()
            .lines()
            .count()
    };

    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history_workers = (fault == McpAppendFault::ReopenBeforeWrite)
        .then(|| actor.retain_history_workers_for_tests());
    settle_receipt_prerequisite_writes(&mut actor, cid).await;
    let original = if fault == McpAppendFault::ReceiptOverlap {
        let handle = handle.clone();
        let reaper = tokio::spawn(async move {
            crate::host::async_runtime::join_ordinary_external_worker_for_tests(&handle, dispatch)
                .await
        });
        let callback = next_completion(&mut actor).await;
        let AsyncRuntimeRequest::CompleteApprovedExternalAction { outcome, .. } = &callback else {
            panic!("the real worker must submit its original result");
        };
        let original = outcome.result.as_ref().unwrap().clone();
        Box::pin(actor.handle_request(callback)).await;
        tokio::time::timeout(Duration::from_secs(5), reaper)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        original
    } else {
        let outcome = execute_counted_fixture_call(dispatch).await;
        let original = outcome.result.as_ref().unwrap().clone();
        let (reply, completed) = tokio::sync::oneshot::channel();
        Box::pin(
            actor.handle_request(AsyncRuntimeRequest::CompleteApprovedExternalAction {
                outcome,
                reply,
            }),
        )
        .await;
        assert!(matches!(
            completed.await.unwrap().unwrap(),
            super::super::super::actor_types::ExternalActionCompletion::Applied(true)
        ));
        original
    };
    assert_eq!(calls(), 1);

    let checked = next_completion(&mut actor).await;
    assert!(matches!(
        &checked,
        AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history }
            if history.is_ok() && work.candidate.turn.turn_id == turn.turn_id
    ));
    assert!(actor.transcript_receipt_predecessor.is_none());
    let (release, predecessor) = tokio::sync::oneshot::channel();
    actor.transcript_receipt_predecessor = Some(predecessor);
    let prior_id = actor.side_effect_routes.next_transcript_claim_id();
    Box::pin(actor.handle_request(checked)).await;
    let id = actor.side_effect_routes.next_transcript_claim_id();
    assert!(id > prior_id);
    let (batch, false) = actor
        .side_effect_routes
        .held_transcript_receipt_for_tests(id, &path)
        .unwrap()
    else {
        panic!("expected an unattempted service receipt for the original archive");
    };
    let batch = batch.clone();
    let first = batch.entries().first().unwrap().sequence;
    assert_eq!(first, prefix.last().unwrap().sequence + 1);
    let receipts = store_root.join(".append-receipts");
    fs::create_dir_all(&receipts).unwrap();
    let receipt = receipts.join(format!("{cid}-{first:020}-{id:020}.json"));
    let staging = receipt.with_extension("json.tmp");
    let conflict = if fault == McpAppendFault::ReceiptOverlap {
        // Change the generated archive after the checked source proposed its
        // suffix but before the real admission worker can inspect it.
        let mut conflicting_row = batch.entries()[0].clone();
        conflicting_row.created_at_unix_seconds ^= 1;
        let mut bytes = prefix_bytes.clone();
        bytes.extend(
            mez_transcript_store::encode_transcript_entry(&conflicting_row)
                .unwrap()
                .bytes(),
        );
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();
        Some(bytes)
    } else {
        fs::create_dir(&staging).unwrap();
        None
    };
    release.send(()).unwrap();

    settle_receipt_prerequisite_writes(&mut actor, cid).await;
    let failed = next_completion(&mut actor).await;
    let AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } = &failed else {
        panic!("expected checked bookkeeping receipt completion");
    };
    let [(failed_id, Err(error))] = results.as_slice() else {
        panic!("expected one failed original receipt: {results:?}");
    };
    assert_eq!(*failed_id, id);
    if let Some(conflict) = conflict {
        assert_eq!(
            error.transcript_receipt_overlap_observations(),
            Some((true, false))
        );
        Box::pin(actor.handle_request(failed)).await;
        assert_eq!(
            actor
                .side_effect_routes
                .held_transcript_receipt_for_tests(id, &path),
            Some((&batch, true))
        );
        let (reply, started) = tokio::sync::oneshot::channel();
        Box::pin(actor.handle_request(AsyncRuntimeRequest::StartTranscriptWriter { reply })).await;
        started.await.unwrap().unwrap();
        assert_eq!(
            actor
                .side_effect_routes
                .held_transcript_receipt_for_tests(id, &path),
            Some((&batch, true)),
            "writer replacement must not redispatch the permanently refused receipt"
        );
        assert!(!actor.side_effect_routes.has_reserved_receipt_slot(id));
        let sibling = mez_agent::transcript::TranscriptEntry {
            conversation_id: "mcp-independent-archive".into(),
            sequence: 1,
            role: TranscriptRole::User,
            turn_id: "independent-turn".into(),
            content: "independent accepted archive source".into(),
            ..batch.entries()[0].clone()
        };
        let sibling_path = store.transcript_path(&sibling.conversation_id).unwrap();
        let sibling_batch =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![sibling.clone()])
                .unwrap();
        let drive = async {
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                handle
                    .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                        path: sibling_path.clone(),
                        store: store.clone(),
                        batch: sibling_batch.clone(),
                    }])
                    .await?;
                run_async_persistence_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 8,
                        drain_limit: 1,
                        idle_interval: Duration::from_millis(1),
                    },
                    |_, _| false,
                )
                .await?;
                assert!(handle.pending_agent_provider_tasks().await?.is_empty());
                Box::pin(probe_control_after_archive_refusal(&handle)).await?;
                Ok::<_, crate::MezError>(
                    !handle
                        .owns_transcript_claim_for_tests(sibling_batch, sibling_path)
                        .await?,
                )
            })
            .await;
            handle.shutdown().await.unwrap();
            result
        };
        let (result, mut exit) = tokio::join!(Box::pin(drive), Box::pin(actor.run()));
        exit.service.terminate_all_pane_processes().unwrap();
        let sibling_retired = result.unwrap().unwrap();
        assert_eq!(fs::read(&path).unwrap(), conflict);
        assert_eq!(calls(), 1);
        let (execution, _, _) = exit
            .service
            .original_completion_source_for_tests(&turn.turn_id, &group)
            .expect("the refused append must retain its original completion source");
        assert_eq!(execution.action_results, [original]);
        assert_eq!(
            store
                .inspect(&sibling.conversation_id)
                .expect("the independent original append must commit"),
            [sibling]
        );
        assert!(sibling_retired);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert_eq!(
            exit.service
                .bookkeeping_failure_for_tests(cid)
                .expect("the original owner must observe refusal, not a pending write")
                .transcript_receipt_overlap_observations(),
            Some((true, false))
        );
        return;
    }
    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
    assert_eq!(
        error.message(),
        "transcript receipt staging path is not a regular file"
    );
    let receipt_diagnostics = |actor: &AsyncRuntimeSessionActor| {
        actor
            .service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::AllPrimaries)
            .into_iter()
            .filter(|event| event.kind == EventKind::Diagnostic)
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).unwrap())
            .filter(|payload| payload["kind"] == "transcript_receipt_admission_failed")
            .collect::<Vec<_>>()
    };
    let diagnostic = serde_json::json!({
        "kind": "transcript_receipt_admission_failed",
        "error_kind": "InvalidState",
    });
    assert!(receipt_diagnostics(&actor).is_empty());
    let mut event_delivery = handle.event_delivery_watcher();
    event_delivery.borrow_and_update();
    Box::pin(actor.handle_request(failed)).await;
    assert!(event_delivery.has_changed().unwrap());
    assert_eq!(receipt_diagnostics(&actor), vec![diagnostic.clone()]);
    assert_eq!(
        actor
            .side_effect_routes
            .held_transcript_receipt_for_tests(id, &path),
        Some((&batch, true))
    );
    assert!(
        actor
            .drain_persistence_claims(64)
            .unwrap()
            .iter()
            .all(|(_, id)| id.is_none())
    );
    assert_eq!(store.inspect(cid).unwrap(), prefix);
    assert_eq!(fs::read(&path).unwrap(), prefix_bytes);
    assert!(store.pending_append_receipts().unwrap().is_empty());
    // The callback has transferred its raw slot into the canonical group;
    // receipt admission is a separate, still outstanding persistence step.
    let (execution, context, _) = actor
        .service
        .original_completion_source_for_tests(&turn.turn_id, &group)
        .unwrap();
    assert_eq!(
        execution.action_results.as_slice(),
        std::slice::from_ref(&original)
    );
    assert_eq!(
        context
            .chronology()
            .iter()
            .filter(|event| {
                event
                    .execution_group_id()
                    .is_some_and(|owner| owner.as_str() == group)
                    && event.block().source == mez_agent::ContextSourceKind::ActionResult
                    && event.block().content == mez_agent::action_result_context_content(&original)
            })
            .count(),
        1
    );
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
    assert_eq!(calls(), 1);

    // Explicit recovery is one admission attempt, not a successful ACK or
    // permission to regenerate the outcome while the obstruction persists.
    for diagnostic_count in 2..=3 {
        let (reply, recovered) = tokio::sync::oneshot::channel();
        Box::pin(actor.handle_request(AsyncRuntimeRequest::RecoverClaimedTranscripts { reply }))
            .await;
        let refused = next_completion(&mut actor).await;
        assert!(
            matches!(&refused, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. }
            if matches!(results.as_slice(), [(retry_id, Err(error))] if *retry_id == id
                && error.kind() == crate::error::MezErrorKind::InvalidState
                && error.message() == "transcript receipt staging path is not a regular file"))
        );
        event_delivery.borrow_and_update();
        Box::pin(actor.handle_request(refused)).await;
        assert_eq!(recovered.await.unwrap().unwrap(), 0);
        assert!(event_delivery.has_changed().unwrap());
        assert_eq!(
            receipt_diagnostics(&actor),
            vec![diagnostic.clone(); diagnostic_count]
        );
        assert_eq!(
            actor
                .side_effect_routes
                .held_transcript_receipt_for_tests(id, &path),
            Some((&batch, true))
        );
        assert!(actor.service.pending_agent_provider_tasks().is_empty());
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert_eq!(fs::read(&path).unwrap(), prefix_bytes);
        assert_eq!(calls(), 1);
    }

    let replacement = "mcp-receipt-replacement";
    assert_ne!(cid, replacement);
    if rebind {
        let (reply, rebound) = tokio::sync::oneshot::channel();
        Box::pin(
            actor.handle_request(AsyncRuntimeRequest::ReplacePersistenceBindingForTests {
                pane: turn.pane_id.clone(),
                conversation: replacement.into(),
                reply,
            }),
        )
        .await;
        rebound.await.unwrap().unwrap();
    }

    fs::remove_dir(&staging).unwrap();
    let (reply, recovered) = tokio::sync::oneshot::channel();
    Box::pin(actor.handle_request(AsyncRuntimeRequest::RecoverClaimedTranscripts { reply })).await;
    assert_eq!(
        actor
            .side_effect_routes
            .held_transcript_receipt_for_tests(id, &path),
        Some((&batch, false))
    );
    let synced = next_completion(&mut actor).await;
    assert!(
        matches!(&synced, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. }
        if matches!(results.as_slice(), [(recovered_id, Ok(Some(_)))] if *recovered_id == id))
    );
    assert!(receipt.is_file());
    let mut admitted = store.pending_append_receipts().unwrap();
    assert_eq!(admitted.len(), 1);
    let suffix = admitted.remove(0);
    assert_eq!(suffix, batch.entries());
    assert!(suffix.iter().all(|row| row.conversation_id == *cid
        && row.turn_id == turn.turn_id
        && row.pane_id == turn.pane_id));
    assert_eq!(suffix.iter().filter(|row| row.role == TranscriptRole::Tool && row.content.contains("hello from mcp")).count(), 1);
    assert_eq!(fs::read(&path).unwrap(), prefix_bytes);
    event_delivery.borrow_and_update();
    Box::pin(actor.handle_request(synced)).await;
    assert_eq!(recovered.await.unwrap().unwrap(), 1);
    assert!(!event_delivery.has_changed().unwrap());
    assert_eq!(receipt_diagnostics(&actor), vec![diagnostic; 3]);
    assert!(
        actor
            .side_effect_routes
            .has_ready_transcript_append_for_tests(64, &|row| row == &suffix[0])
    );
    assert!(actor.service.pending_agent_provider_tasks().is_empty());

    if let Some(workers) = history_workers {
        let session = actor.service.session().clone();
        actor.service.terminate_all_pane_processes().unwrap();
        drop(actor);
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), workers.join())
            .await
            .expect("original history workers must retire before reopening")
            .unwrap();
        drop(store);

        let reopened = crate::storage::transcript::AgentTranscriptStore::new(store_root);
        assert_eq!(fs::read(&path).unwrap(), prefix_bytes);
        assert_eq!(
            reopened.pending_append_receipts().unwrap(),
            vec![suffix.clone()]
        );
        let expected = [prefix, suffix].concat();
        for _ in 0..2 {
            let session = session.clone();
            let root = root.0.clone();
            let pane = turn.pane_id.clone();
            let conversation = cid.clone();
            // Keep factory and runtime polling off the original MCP fixture's stack frames.
            tokio::spawn(async move {
                restart_mcp_archive_session(session, &root, &pane, &conversation).await;
            })
            .await
            .unwrap();
            assert_eq!(reopened.inspect(cid).unwrap(), expected);
            assert!(fs::read(&path).unwrap().starts_with(&prefix_bytes));
            assert!(reopened.pending_append_receipts().unwrap().is_empty());
            assert!(!receipt.exists());
            assert_eq!(calls(), 1);
        }
        return;
    }

    let persistent_fault = fault == McpAppendFault::Persistent;
    let writer = async {
        let append_faults = match fault {
            McpAppendFault::BeforeWrite => 2,
            McpAppendFault::Persistent => u8::MAX,
            _ => 0,
        };
        if append_faults != 0 {
            // The writer tries the same receipt twice in one physical dispatch.
            store.fail_transcript_append_attempts(append_faults);
            let refused = run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: if persistent_fault { 8 } else { 1 },
                    idle_interval: Duration::from_millis(1),
                    ..Default::default()
                },
                |_, _| false,
            )
            .await
            .unwrap();
            if persistent_fault {
                let observe = async || {
                    let (state, ownership) = handle
                        .provider_turn_state_and_ownership_for_tests(&turn.turn_id)
                        .await
                        .unwrap();
                    let held = handle
                        .owns_transcript_claim_for_tests(batch.clone(), path.clone())
                        .await
                        .unwrap();
                    let hidden = handle
                        .pending_agent_provider_tasks()
                        .await
                        .unwrap()
                        .is_empty();
                    (state.is_some(), ownership, held, hidden)
                };
                let before = observe().await;
                let sibling_store = crate::storage::transcript::AgentTranscriptStore::new(
                    root.0.join("healthy-transcripts"),
                );
                let sibling = mez_agent::transcript::TranscriptEntry {
                    conversation_id: "independent-after-exhaustion".into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "independent-turn".into(),
                    agent_id: "agent-%2".into(),
                    pane_id: "%2".into(),
                    content: "independent write after MCP archive exhaustion".into(),
                };
                let sibling_path = sibling_store
                    .transcript_path(&sibling.conversation_id)
                    .unwrap();
                let queued = handle
                    .queue_service_transcript_for_tests(
                        RuntimeSideEffect::PersistTranscriptEntries {
                            store: sibling_store.clone(),
                            path: sibling_path,
                            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(
                                vec![sibling.clone()],
                            )
                            .unwrap(),
                        },
                    )
                    .await
                    .unwrap();
                let replacement = run_async_persistence_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 2,
                        idle_interval: Duration::from_millis(1),
                        ..Default::default()
                    },
                    |_, _| false,
                )
                .await
                .unwrap();
                let after = observe().await;
                let sibling_rows = sibling_store.inspect(&sibling.conversation_id);
                let sibling_receipts = sibling_store.pending_append_receipts().unwrap();
                handle.shutdown().await.unwrap();
                assert_eq!(queued, 1);
                assert_eq!(
                    (
                        replacement.drained,
                        replacement.completed,
                        replacement.failed
                    ),
                    (1, 1, 0)
                );
                assert_eq!(sibling_rows.unwrap(), vec![sibling]);
                assert!(sibling_receipts.is_empty());
                return Some((refused.failed, before, after));
            }
            assert_eq!(refused.failed, 1);
            assert_eq!(refused.applied_events, 1);
            assert_eq!(fs::read(&path).unwrap(), prefix_bytes);
            assert_eq!(
                store.pending_append_receipts().unwrap(),
                vec![suffix.clone()]
            );
            assert!(receipt.is_file());
            assert!(
                handle
                    .owns_transcript_claim_for_tests(batch.clone(), path.clone())
                    .await
                    .unwrap()
            );
            assert_eq!(
                handle
                    .provider_turn_state_and_ownership_for_tests(&turn.turn_id)
                    .await
                    .unwrap()
                    .1,
                (true, false)
            );
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(handle.drain_agent_provider_dispatch_side_effects(64).await.unwrap().iter().all(|effect| {
                !matches!(effect, RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } if turn_id == &turn.turn_id)
            }));
            assert_eq!(calls(), 1);
        }
        if fault == McpAppendFault::AfterFirstRow {
            assert!(
                suffix.len() > 1,
                "the fixture must have a missing suffix to repair"
            );
            store.fail_transcript_append_after_first();
        }
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig::default(),
            |_, _| true,
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 0);
        if fault == McpAppendFault::AfterFirstRow {
            let archive = fs::read(&path).unwrap();
            let appended = archive.strip_prefix(prefix_bytes.as_slice()).unwrap();
            let first_row_end = appended.iter().position(|byte| *byte == b'\n').unwrap() + 1;
            // The successful reconciliation reports only the bytes it appended.
            // The first durable row came from the interrupted invocation.
            assert_eq!(report.completed, 1);
            assert_eq!(report.bytes_written, appended.len() - first_row_end);
        }
        assert!(
            !handle
                .owns_transcript_claim_for_tests(batch.clone(), path.clone())
                .await
                .unwrap()
        );
        if rebind {
            let offers = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await
                .unwrap();
            let provider_offers = offers
                .into_iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::DispatchAgentProvider { agent_id, turn_id } => {
                        Some((agent_id, turn_id))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let [(agent_id, turn_id)] = provider_offers.as_slice() else {
                panic!("writer ACK must offer exactly one stale turn for retirement");
            };
            assert_eq!(agent_id.as_str(), turn.agent_id);
            assert_eq!(turn_id, &turn.turn_id);
            assert!(
                handle
                    .claim_configured_agent_provider_task(agent_id.clone(), turn_id.clone())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        handle.shutdown().await.unwrap();
        None
    };
    let (exhaustion, mut exit) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(Box::pin(writer), Box::pin(actor.run()))
    })
    .await
    .expect("the original archive writer and actor must finish");
    let ready = exit.service.pending_agent_provider_tasks();
    if rebind {
        let bound = exit.service.agent_shell_store().get(&turn.pane_id).unwrap();
        assert_eq!(bound.session_id, replacement);
        assert!(bound.running_turn_id.is_none());
        assert!(!store.transcript_path(replacement).unwrap().exists());
        assert_eq!(
            exit.service.provider_ownership_for_tests(&turn.turn_id),
            (false, false)
        );
    }
    exit.service.terminate_all_pane_processes().unwrap();
    if persistent_fault {
        let fenced = (true, (true, false), true, true);
        assert_eq!(exhaustion, Some((3, fenced, fenced)));
        let failures: Vec<_> = exit
            .service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::AllPrimaries)
            .into_iter()
            .filter(|event| event.kind == EventKind::Diagnostic)
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
            .filter(|payload| {
                payload["target"] == "transcript"
                    && payload["state"] == "failed"
                    && payload["conversation_id"].as_str() == Some(cid.as_str())
                    && payload["first_sequence"].as_u64() == Some(first)
            })
            .collect();
        assert_eq!(failures.len(), 3);
        assert_eq!(failures[0]["retryable"], true);
        assert_eq!(failures[1]["retryable"], true);
        assert_eq!(failures[2]["retryable"], false);
        assert!(
            failures[2]["error"]
                .as_str()
                .unwrap()
                .starts_with("ordinary MCP archive write retries exhausted: ")
        );
        assert!(ready.is_empty());
        assert!(receipt.is_file());
        assert_eq!(store.pending_append_receipts().unwrap(), vec![suffix]);
        assert_eq!(fs::read(&path).unwrap(), prefix_bytes);
        assert_eq!(calls(), 1);
        return;
    }
    drop(exit);
    assert_eq!(
        ready
            .iter()
            .map(|task| task.turn_id.as_str())
            .collect::<Vec<_>>(),
        if rebind {
            Vec::new()
        } else {
            vec![turn.turn_id.as_str()]
        }
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert_eq!(store.inspect(cid).unwrap(), [prefix, suffix].concat());
    assert_eq!(calls(), 1);
}

/// A real nonterminal bookkeeping producer temporarily hides an already owned
/// provider task. Checked adoption must recover that SAME task when it becomes
/// ready, not allocate a replacement turn or enrol the previously ready title.
/// The inert execution is ordinary transcript projection input, not evidence
/// that inference ran. Receipt admission is observed before fixture teardown.
#[tokio::test(flavor = "current_thread")]
async fn accepted_bookkeeping_completion_recovers_released_provider() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    let history_workers = actor.retain_history_workers_for_tests();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(
        actor
            .service
            .complete_agent_prompt_history_preparation(&dispatch, history)
            .unwrap()
    );
    let task = actor.service.pending_agent_provider_tasks().remove(0);
    let turn = actor
        .service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let execution = mez_agent::AgentTurnExecution {
        request: mez_agent::ModelRequest {
            provider: "runtime-batch".into(),
            model: "test".into(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: None,
            thinking_enabled: None,
            latency_preference: None,
            prompt_cache_retention: None,
            max_output_tokens: None,
            temperature: None,
            stop: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: task.turn_id.clone(),
            agent_id: task.agent_id.clone(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: true,
            interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
            allowed_actions: mez_agent::AllowedActionSet::capability_decision(),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "retain accepted completion dispatch".into(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: "inert bookkeeping projection".into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: Vec::new(),
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
    };
    assert_eq!(
        actor
            .service
            .persist_runtime_agent_turn_execution_transcript(&turn, &execution)
            .unwrap(),
        0
    );
    let mut candidates = actor.service.claim_bookkeeping_candidates();
    assert_eq!(candidates.len(), 1);
    let work = candidates.remove(0);
    assert!(actor.service.agent_provider_task_is_pending(&task.turn_id));
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
    let history = work.execute();
    assert!(history.is_ok());
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history }),
    )
    .await;
    assert!(actor.side_effect_routes.has_held_transcript_receipts());
    settle_receipt_prerequisite_writes(&mut actor, &turn.conversation_id).await;
    let completion = next_completion(&mut actor).await;
    assert!(
        matches!(&completion, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } if !results.is_empty() && results.iter().all(|(_, result)| result.is_ok()))
    );
    Box::pin(actor.handle_request(completion)).await;
    assert_eq!(
        actor
            .refused_dispatch_sources
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec![SourceDispatch::Provider(task.turn_id.clone())]
    );
    actor.drain_timer_side_effects(64).unwrap();
    assert!(
        matches!(actor.drain_agent_provider_dispatch_side_effects(64).unwrap().as_slice(), [RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }] if turn_id == &task.turn_id)
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    actor
        .service
        .cancel_agent_session_title_task(&turn.conversation_id);
    // A received receipt proves the write result, not the wrapper's exit.
    // Close ingress and drop the actor before observing its original handles.
    actor.sender.close();
    drop(actor);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), history_workers.join())
        .await
        .unwrap()
        .unwrap();
    assert!(joined > 0, "actual receipt admission was not retained");
}

/// Checked bookkeeping is an accepted source boundary too. Fill the original
/// queue, produce a genuine stopped-turn candidate, then adopt its real archive
/// read. An unrelated service-owned input must remain retained until progress,
/// while append-receipt admission completes before generated storage is removed.
#[tokio::test(flavor = "current_thread")]
async fn accepted_bookkeeping_completion_preserves_service_sources() {
    let (_root, mut actor, primary, dispatch) = history_at_capacity();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(
        actor
            .service
            .complete_agent_prompt_history_preparation(&dispatch, history)
            .unwrap()
    );
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    let mut candidates = actor.service.claim_bookkeeping_candidates();
    assert_eq!(candidates.len(), 1);
    let work = candidates.remove(0);
    let conversation = work.candidate.turn.conversation_id.clone();
    let history = work.execute();
    assert!(history.is_ok());
    actor
        .service
        .queue_deferred_pane_input_for_tests(RuntimeSideEffect::WritePaneInputPriority {
            pane_id: "%1".into(),
            bytes: b"accepted-service-input".to_vec(),
        });
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history }),
    )
    .await;
    assert!(actor.side_effect_routes.has_held_transcript_receipts());
    settle_receipt_prerequisite_writes(&mut actor, &conversation).await;
    let completion = next_completion(&mut actor).await;
    assert!(
        matches!(&completion, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } if !results.is_empty() && results.iter().all(|(_, result)| result.is_ok()))
    );
    Box::pin(actor.handle_request(completion)).await;
    actor.drain_timer_side_effects(64).unwrap();
    let effects = actor.drain_runtime_side_effects(64).unwrap();
    assert_eq!(effects.iter().filter(|effect| matches!(effect, RuntimeSideEffect::WritePaneInputPriority { bytes, .. } if bytes == b"accepted-service-input")).count(), 1, "{effects:?}");
    assert!(actor.service.pending_agent_provider_tasks().is_empty());
}
