//! Actual actor completion and native continuity over retained replay ownership.
//!
//! The external worker outcomes are inert synthetic values, but admission,
//! source append, claim, publication holds, retirement and provider queueing use
//! the production paths. No HTTP, paid model or action subprocess is executed;
//! the provider-handoff regression runs only its read-only path-scope resolver.

use super::*;
use mez_agent::{AgentContext, ReplayConversationId, ReplayEpochContext};

/// Successful linear continuation must persist its original closure, not just
/// close the live body. Otherwise a fresh history reader permanently pins the
/// already completed native batch after its runtime receipt has disappeared.
#[tokio::test]
async fn runtime_completion_replay_closure_survives_cold_history() {
    let mut fixture = fixture().await;
    settle_with_publication_held(&mut fixture);
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(false);
    fixture.service.retry_completion_publications();
    let group = mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap();
    assert!(
        fixture
            .service
            .agent_provider_task_is_pending(&fixture.turn.turn_id)
    );
    assert!(
        !fixture.service.agent_turn_contexts()[&fixture.turn.turn_id]
            .execution_group_is_pending(&group)
    );
    for work in fixture.service.claim_bookkeeping_candidates() {
        let history = work.execute();
        assert!(
            fixture
                .service
                .complete_bookkeeping_candidate(work, history)
                .unwrap()
        );
    }
    let store = AgentTranscriptStore::new(fixture._root.0.join("transcripts"));
    let states = store
        .inspect(&fixture.turn.conversation_id)
        .unwrap()
        .into_iter()
        .filter_map(|row| {
            mez_agent::transcript::TranscriptExecutionStateRecord::from_transcript_content(
                &row.content,
            )
            .unwrap()
        })
        .filter(|record| record.state().group() == fixture.group)
        .collect::<Vec<_>>();
    assert!(
        !states
            .last()
            .expect("original producer lifecycle must be archived")
            .state()
            .is_pending(),
        "archive retained pending state after successful continuation"
    );
    let owner = cold_replay(&fixture._root.0, &fixture.turn.conversation_id);
    assert!(!owner.context().execution_group_is_pending(&group));
    assert_group_is_compactable(owner, &group);
}

/// The incident's large issue listings took the inline path, not the native
/// completion owner. Repeated successful query/say batches must close in both
/// provider executors and remain eligible after terminal archive and cold read.
#[tokio::test]
async fn runtime_completion_replay_inline_queries_close_across_executors_and_reload() {
    for asynchronous in [false, true] {
        let root = CompletionRoot(
            temp_root("inline-issue-replay"),
            CompletionRootCleanup::RemoveOwned,
        );
        let mut service = test_runtime_service();
        service.set_config_root(root.0.clone());
        service.set_agent_transcript_store(AgentTranscriptStore::new(root.0.join("transcripts")));
        service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        mark_test_pane_ready(&mut service, "%1");
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let started = service
            .start_agent_prompt_turn("%1", "inspect isolated issue snapshots")
            .unwrap();
        let turn = started.turn_id;
        let mut groups = Vec::new();
        for index in 0..3 {
            let mut response = runtime_say_response(&turn, "collected issue snapshot", false);
            response.action_batch.as_mut().unwrap().actions[0].id = format!("say-{index}");
            response
                .action_batch
                .as_mut()
                .unwrap()
                .actions
                .push(AgentAction {
                    id: format!("query-{index}"),
                    payload: AgentActionPayload::IssueQuery {
                        kind: None,
                        state: None,
                        text: Some(format!("isolated-{index}")),
                        limit: Some(10),
                        refresh: false,
                    },
                });
            let provider = RuntimeBatchProvider { response };
            let profile = runtime_model_profile("runtime-batch", "test");
            let execution = if asynchronous {
                Box::pin(service.execute_agent_turn_with_provider_async(&turn, &provider, profile))
                    .await
            } else {
                service.execute_agent_turn_with_provider(&turn, &provider, profile)
            }
            .unwrap();
            assert!(
                execution
                    .action_results
                    .iter()
                    .all(|result| result.status == ActionStatus::Succeeded)
            );
            let body = &service.agent_turn_contexts()[&turn];
            let group = body
                .chronology()
                .iter()
                .rev()
                .find(|event| event.block().source == ContextSourceKind::TranscriptAssistant)
                .unwrap()
                .execution_group_id()
                .unwrap()
                .clone();
            assert!(
                !body.execution_group_is_pending(&group),
                "executor async={asynchronous}, batch={index}"
            );
            groups.push(group);
        }
        let mut response = runtime_say_response(&turn, "finished snapshots", true);
        response.action_batch.as_mut().unwrap().actions[0].id = "finished-snapshots".into();
        let provider = RuntimeBatchProvider { response };
        service
            .execute_agent_turn_with_provider(
                &turn,
                &provider,
                runtime_model_profile("runtime-batch", "test"),
            )
            .unwrap();
        for work in service.claim_bookkeeping_candidates() {
            let history = work.execute();
            assert!(
                service
                    .complete_bookkeeping_candidate(work, history)
                    .unwrap()
            );
        }
        let conversation = &service
            .agent_turn_ledger()
            .turn(&turn)
            .unwrap()
            .conversation_id;
        let owner = cold_replay(&root.0, conversation);
        for group in groups {
            assert!(!owner.context().execution_group_is_pending(&group));
            assert_group_is_compactable(owner.clone(), &group);
        }
    }
}

/// Reopens the actual archive in a fresh runtime with no original live receipts.
fn cold_replay(root: &std::path::Path, conversation: &str) -> ReplayEpochContext {
    let mut reader = test_runtime_service();
    reader.set_config_root(root.to_owned());
    reader.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    let primary = reader
        .attach_primary("reader", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    mark_test_pane_ready(&mut reader, "%1");
    reader
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    reader
        .execute_agent_shell_command(&primary, &format!("/resume {conversation}"))
        .unwrap();
    assert!(
        reader
            .run_pending_deferred_agent_command_for_tests()
            .unwrap()
            .is_some()
    );
    assert_eq!(
        reader.agent_shell_store().get("%1").unwrap().session_id,
        conversation
    );
    crate::runtime::execute_runtime_agent_prompt_history_work(
        reader.prepare_runtime_agent_prompt_history_work("%1"),
    )
    .unwrap()
    .replay_owner()
    .unwrap()
    .expect("saved original source must have a canonical owner")
}

/// Actual closed source must enter the summary selection; an unset flag alone
/// would not prove that recoverability and whole-group eligibility survived.
fn assert_group_is_compactable(
    mut owner: ReplayEpochContext,
    group: &mez_agent::ContextExecutionGroupId,
) {
    let mez_agent::ReplayCompactionPreparation::Ready(plan) = owner
        .prepare_compaction(mez_agent::ReplayTailPolicy::new(128_000, 0).unwrap())
        .unwrap()
    else {
        panic!("closed original source must be compactable")
    };
    let prepared = owner
        .prepare_compaction_publication(
            plan,
            mez_agent::ReplayHeadPublication::Summary("closed source summary".into()),
        )
        .unwrap();
    owner.adopt_compaction_publication(&prepared).unwrap();
    assert!(
        !owner
            .context()
            .chronology()
            .iter()
            .any(|event| event.execution_group_id() == Some(group))
    );
}

/// The real completion group's retired receipt must not release a later
/// protection allocation for the same unchanged native source. All original
/// callback/publication gates have succeeded before the explicit renewal.
#[tokio::test]
async fn runtime_completion_replay_retired_receipt_cannot_close_renewed_protection() {
    let mut fixture = fixture().await;
    let retired = settle_with_publication_held(&mut fixture);
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(false);
    fixture.service.retry_completion_publications();
    let group = mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap();
    let context = fixture
        .service
        .agent_turn_contexts_mut()
        .get_mut(&fixture.turn.turn_id)
        .unwrap();
    assert!(!context.execution_group_is_pending(&group));
    let chronology = context.chronology().to_vec();
    context.retain_pending_execution_group(&group).unwrap();
    assert_eq!(context.chronology(), chronology);
    assert!(
        fixture
            .service
            .retry_completion_replay_retirement_for_tests(&fixture.turn.turn_id)
            .is_err(),
        "retired completion adopted renewed protection"
    );
    assert!(
        fixture
            .service
            .completion_replay_context_for_tests(&fixture.turn.turn_id)
            .unwrap()
            .execution_group_is_pending(&group)
    );
    assert_eq!(
        fixture
            .service
            .completion_replay_owner_for_tests(&fixture.turn.turn_id),
        Some(&retired)
    );
}

/// A completion remains the provider handoff owner while legitimate compaction
/// covers its already-closed native source. Repeated publication and retirement
/// must preserve continuation and Stop without replaying its completed actions.
#[tokio::test]
async fn runtime_completion_replay_retirement_survives_compaction() {
    qualify_compacted_completion_handoff(false).await;
}

/// Reopen the compacted group after continuation is eligible so the real
/// claim sees a stale allocation, rather than a publication hold.
#[test]
fn runtime_completion_replay_stale_compacted_receipt_is_refused_at_claim() {
    // Match the existing supervised provider fixture's test stack.
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(qualify_compacted_completion_handoff(true));
        })
        .unwrap()
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

async fn qualify_compacted_completion_handoff(reopen_source: bool) {
    let listener = if reopen_source {
        Some(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap())
    } else {
        None
    };
    let mut fixture = match &listener {
        Some(listener) => {
            let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
            fixture_with_endpoint(false, &endpoint).await
        }
        None => fixture().await,
    };
    let completed = settle_with_publication_held(&mut fixture);
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(false);
    fixture.service.retry_completion_publications();
    let group = mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap();
    for summary in ["first compacted completion", "second compacted completion"] {
        let context = fixture
            .service
            .agent_turn_contexts_mut()
            .get_mut(&fixture.turn.turn_id)
            .unwrap();
        context
            .update_replay_owner(|owner| {
                assert!(owner.execution_group_finished(&completed));
                owner.append_fact("next source", "new compactable evidence")?;
                let mez_agent::ReplayCompactionPreparation::Ready(plan) = owner
                    .prepare_compaction(mez_agent::ReplayTailPolicy::new(128_000, 0).unwrap())?
                else {
                    panic!("expected compactable completed source")
                };
                let prepared = owner.prepare_compaction_publication(
                    plan,
                    mez_agent::ReplayHeadPublication::Summary(summary.into()),
                )?;
                owner.adopt_compaction_publication(&prepared)?;
                owner.adopt_compaction_publication(&prepared)?;
                assert!(
                    !owner
                        .context()
                        .chronology()
                        .iter()
                        .any(|event| event.execution_group_id() == Some(&group))
                );
                assert!(!owner.context().execution_group_is_pending(&group));
                Ok(())
            })
            .unwrap();
        fixture
            .service
            .retry_completion_replay_retirement_for_tests(&fixture.turn.turn_id)
            .unwrap();
        // The first completion already queued this continuation; another
        // admission is a no-op, not a second provider task or an error.
        fixture
            .service
            .admit_completion_provider_continuation(&fixture.turn.turn_id)
            .unwrap();
        assert!(
            fixture
                .service
                .agent_provider_task_is_pending(&fixture.turn.turn_id)
        );
    }
    // Freeze and accept the real next provider claim without executing its
    // inference request. This rechecks retirement at the incident boundary.
    if let Some(request) = fixture
        .service
        .primary_path_resolution_request("%1")
        .unwrap()
    {
        let command = mez_agent::shell::pane_path_resolution_command(
            &request,
            mez_agent::ShellClassification::PosixSh,
        )
        .unwrap();
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(&fixture._root.0)
            .output()
            .unwrap();
        assert!(output.status.success());
        let key = fixture
            .service
            .path_resolution_cache_key("%1", &request)
            .unwrap();
        fixture
            .service
            .observe_path_resolution_transaction_end(
                "completion-handoff-resolution",
                "%1",
                0,
                key,
                &String::from_utf8(output.stdout).unwrap(),
                false,
            )
            .unwrap();
    }
    for work in fixture.service.claim_bookkeeping_candidates() {
        let history = work.execute();
        assert!(
            fixture
                .service
                .complete_bookkeeping_candidate(work, history)
                .unwrap()
        );
    }
    if let Some(listener) = listener {
        fixture
            .service
            .agent_turn_contexts_mut()
            .get_mut(&fixture.turn.turn_id)
            .unwrap()
            .append_assistant_event("reopened source", "new source outside receipt", group)
            .unwrap();
        qualify_supervised_replay_refusal(&mut fixture, listener).await;
        return;
    }
    let dispatch = fixture
        .service
        .claim_configured_agent_provider_task(
            &AgentId::opaque(fixture.turn.agent_id.clone()).unwrap(),
            &fixture.turn.turn_id,
        )
        .unwrap()
        .unwrap_or_else(|| {
            panic!(
                "compacted completion must remain claimable: {:?}; trace={:?}",
                fixture
                    .service
                    .completion_provider_queue_flags_for_tests(&fixture.turn.turn_id),
                fixture.service.agent_pane_trace_log_text("%1")
            )
        });
    let (_, handoff) = fixture
        .service
        .record_claimed_agent_provider_task(&dispatch, 1, 30_000)
        .unwrap();
    assert!(fixture.service.accept_completion_provider_handoff(&handoff));
    assert!(
        fixture
            .service
            .completion_replay_owner_for_tests(&fixture.turn.turn_id)
            .is_none()
    );
    fixture
        .service
        .execute_agent_shell_command(&fixture.primary, "/stop")
        .unwrap();
    assert!(
        !fixture
            .service
            .agent_provider_failure_is_refused(&fixture.turn.turn_id)
    );
    assert!(
        fixture
            .service
            .agent_turn_contexts()
            .get(&fixture.turn.turn_id)
            .is_none()
    );
}

/// Drives the production supervisor, claim handler, and writer. Only the
/// independent pane may reach the loopback provider after handoff refusal.
async fn qualify_supervised_replay_refusal(
    fixture: &mut CompletionFixture,
    listener: tokio::net::TcpListener,
) {
    use crate::host::async_runtime::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let original = fixture.retained();
    let turn = fixture.turn.clone();
    let pane = fixture
        .service
        .session
        .split_active_pane(&fixture.primary, SplitDirection::Vertical)
        .unwrap()
        .to_string();
    let root = &fixture._root.0;
    fixture
        .service
        .set_pane_current_working_directory(&pane, root.clone());
    fixture
        .service
        .set_pane_environment_signature_for_tests(&pane, test_environment_signature(root));
    mark_test_pane_ready(&mut fixture.service, &pane);
    fixture
        .service
        .agent_shell_store_mut()
        .enter_or_resume(&pane)
        .unwrap();
    let safe = fixture
        .service
        .start_agent_prompt_turn(&pane, "independent replay sibling")
        .unwrap();
    if let Some(request) = fixture
        .service
        .primary_path_resolution_request(&pane)
        .unwrap()
    {
        let command = mez_agent::shell::pane_path_resolution_command(
            &request,
            mez_agent::ShellClassification::PosixSh,
        )
        .unwrap();
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success());
        let key = fixture
            .service
            .path_resolution_cache_key(&pane, &request)
            .unwrap();
        fixture
            .service
            .observe_path_resolution_transaction_end(
                "safe-replay-sibling-resolution",
                &pane,
                0,
                key,
                std::str::from_utf8(&output.stdout).unwrap(),
                false,
            )
            .unwrap();
    }
    let service = std::mem::replace(&mut fixture.service, test_runtime_service());
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let effects = AsyncRuntimeSideEffectServiceConfig {
        max_polls: u64::MAX,
        drain_limit: 32,
        idle_interval: Duration::from_millis(1),
    };
    let services = vec![
        build_async_persistence_side_effect_service("persistence", handle.clone(), effects)
            .unwrap(),
        build_async_agent_provider_service(
            "providers",
            handle.clone(),
            AsyncAgentProviderServiceConfig::new(1).unwrap(),
        )
        .unwrap(),
        build_async_runtime_timer_side_effect_service(
            "timers",
            handle.clone(),
            effects,
            crate::runtime::current_unix_millis(),
        )
        .unwrap(),
    ];
    let (finish, finished) = tokio::sync::oneshot::channel();
    let supervision = async {
        let result = supervise_async_runtime_services(services, async {
            let _ = finished.await;
        })
        .await;
        (result, handle.shutdown().await)
    };
    let client = async {
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            while handle.provider_turn_state_and_ownership_for_tests(&turn.turn_id).await.unwrap().0 != Some(AgentTurnState::Blocked) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                bytes.push(socket.read_u8().await.unwrap());
                assert!(bytes.len() <= 64 * 1024);
            }
            let headers = std::str::from_utf8(&bytes).unwrap();
            let length: usize = headers.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
            }).unwrap();
            assert!(length <= 1024 * 1024);
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();
            let wire = std::str::from_utf8(&body).unwrap();
            assert!(wire.contains("independent replay sibling"));
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let content = serde_json::json!({"rationale":"finish independent work", "actions":[{
                "type":"say", "status":"final", "content_type":"text/plain; charset=utf-8", "text":"replay sibling completed"
            }]}).to_string();
            let (kind, response) = if request["stream"] == true {
                let delta = serde_json::json!({"id":"safe","model":"test","choices":[{"index":0,"delta":{"role":"assistant","content":content},"finish_reason":null}]});
                let end = serde_json::json!({"id":"safe","model":"test","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                ("text/event-stream", format!("data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n"))
            } else {
                ("application/json", serde_json::json!({"id":"safe","model":"test","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]}).to_string())
            };
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
            drop(socket);
            while handle.provider_turn_state_and_ownership_for_tests(&safe.turn_id).await.unwrap().0 != Some(AgentTurnState::Completed) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(handle.lifecycle_state().await.unwrap(), crate::runtime::RuntimeLifecycleState::Running);
            assert_eq!(handle.provider_turn_state_and_ownership_for_tests(&turn.turn_id).await.unwrap(), (Some(AgentTurnState::Blocked), (false, false)));
        }).await;
        let _ = finish.send(());
        result
    };
    let ((supervision, shutdown), result, exit) = tokio::join!(supervision, client, actor.run());
    fixture.service = exit.service;
    assert!(supervision.is_ok(), "{supervision:?}");
    shutdown.unwrap();
    let refusal = fixture
        .service
        .ensure_provider_failure_pane_open(&turn.pane_id)
        .unwrap_err();
    assert!(refusal.message().contains("completion original replay retirement refused: execution closure has a stale owner or source frontier"), "{refusal}");
    let (_, execution) = fixture
        .service
        .provider_failure_source_for_tests(&turn.turn_id)
        .unwrap();
    assert_eq!(execution.unwrap().action_results, original.action_results);
    result.expect("supervised refusal and independent provider completion");
}

/// A completed no-action response has no native/effect retirement obligation.
/// Its actual append closes only that response; a different pending native
/// completion group remains protected and an exact replay appends nothing.
#[tokio::test]
async fn runtime_completion_replay_no_action_response_closes_only_its_source() {
    let mut fixture = fixture().await;
    let mut execution = fixture.retained();
    execution.response.raw_text = "settled plain response".into();
    execution.response.action_batch = None;
    execution.response.provider_transcript_events.clear();
    execution.action_results.clear();
    fixture
        .service
        .append_agent_execution_chronology(&fixture.turn, &execution)
        .unwrap();
    let context = fixture
        .service
        .agent_turn_contexts()
        .get(&fixture.turn.turn_id)
        .unwrap();
    let group = context
        .chronology()
        .last()
        .unwrap()
        .execution_group_id()
        .unwrap()
        .clone();
    assert!(!context.execution_group_is_pending(&group));
    assert!(context.execution_group_is_pending(
        &mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap()
    ));
    let before = context.clone();
    fixture
        .service
        .append_agent_execution_chronology(&fixture.turn, &execution)
        .unwrap();
    assert_eq!(
        fixture
            .service
            .agent_turn_contexts()
            .get(&fixture.turn.turn_id),
        Some(&before)
    );
}

/// A genuine result append against an unexpectedly advanced original group
/// must reject before changing the live body or its retained retirement fence.
/// Unlike the no-op duplicate control, this would otherwise append new source.
#[tokio::test]
async fn runtime_completion_replay_conflicting_append_is_atomic() {
    let mut fixture = fixture().await;
    let original = fixture
        .service
        .completion_replay_owner_for_tests(&fixture.turn.turn_id)
        .unwrap()
        .clone();
    fixture
        .service
        .agent_turn_contexts_mut()
        .get_mut(&fixture.turn.turn_id)
        .unwrap()
        .append_assistant_event(
            "unqualified later source",
            "original fence changed",
            mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap(),
        )
        .unwrap();
    let before = fixture
        .service
        .agent_turn_contexts()
        .get(&fixture.turn.turn_id)
        .unwrap()
        .clone();
    assert!(
        fixture
            .service
            .append_action_result_context_if_absent(&fixture.turn.turn_id, &fixture.expected)
            .is_err()
    );
    assert_eq!(
        fixture
            .service
            .agent_turn_contexts()
            .get(&fixture.turn.turn_id),
        Some(&before)
    );
    assert_eq!(
        fixture
            .service
            .completion_replay_owner_for_tests(&fixture.turn.turn_id),
        Some(&original)
    );
}

/// Admits native source and the same two real external-action attempt owners
/// as the established completion fixture, with replay ownership selected first.
async fn fixture() -> CompletionFixture {
    Box::pin(fixture_with_final_turn(false)).await
}

/// Selects real terminal versus continuation settlement before source admission.
async fn fixture_with_final_turn(final_turn: bool) -> CompletionFixture {
    fixture_with_endpoint(final_turn, "http://127.0.0.1:9/v1").await
}

async fn fixture_with_endpoint(final_turn: bool, endpoint: &str) -> CompletionFixture {
    let root = CompletionRoot(
        temp_root("replay-completion-source"),
        CompletionRootCleanup::RemoveOwned,
    );
    fs::create_dir(root.0.join("transcripts")).unwrap();
    let mut service = RuntimeServiceFixture::new()
        .control_socket(root.0.join("control.sock"))
        .build();
    // Any issued request stays on loopback and auth cannot consult user state.
    service.set_config_root(root.0.clone());
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root.0),
    ));
    service
        .replace_config_layers(vec![crate::config::ConfigLayer {
            name: "replay-completion-source".into(),
            path: None,
            format: crate::config::ConfigFormat::Toml,
            scope: crate::config::ConfigScope::Primary,
            trusted: true,
            text: format!("[agents]\nrouting=false\ndefault_provider=\"runtime-batch\"\ndefault_model_profile=\"default\"\nshell_mode=\"pane\"\n[providers.runtime-batch]\nkind=\"openai-compatible\"\nbase_url=\"{endpoint}\"\nmodels=[\"test\"]\ndefault_model=\"test\"\n[providers.runtime-batch.options]\nmaap_output=\"structured_json\"\nstructured_output=\"json_schema\"\n[model_profiles.default]\nprovider=\"runtime-batch\"\nmodel=\"test\"\ncontext_window_tokens=128000\n[permissions]\napproval_policy=\"ask\"\nsandbox=\"policy-only\"\n"),
        }])
        .unwrap();
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.0.join("transcripts")));
    let primary = service
        .attach_primary("primary", true, Size::new(120, 32).unwrap(), 120)
        .unwrap();
    service.set_pane_current_working_directory("%1", root.0.clone());
    service.set_pane_environment_signature_for_tests("%1", test_environment_signature(&root.0));
    service.set_project_trust_store(crate::security::project::ProjectTrustStore::default(), None);
    mark_test_pane_ready(&mut service, "%1");
    Box::pin(CompletionFixture::admit_prepared_with_replay(
        service, primary, root, final_turn, false, true,
    ))
    .await
}

/// Terminal completion must enforce the same original source fence before
/// deleting live context. A valid paired group reaches Completed; a later append
/// must retain protected original backing instead of reporting terminal success.
#[tokio::test]
async fn runtime_completion_replay_terminal_retirement_keeps_original_fence() {
    for changed in [false, true] {
        let mut fixture = fixture_with_final_turn(true).await;
        settle_with_publication_held(&mut fixture);
        if changed {
            fixture
                .service
                .agent_turn_contexts_mut()
                .get_mut(&fixture.turn.turn_id)
                .unwrap()
                .append_assistant_event(
                    "late terminal source",
                    "outside original terminal fence",
                    mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap(),
                )
                .unwrap();
        }
        fixture
            .service
            .hold_agent_presentation_installs_for_tests(false);
        fixture.service.retry_completion_publications();
        let state = fixture
            .service
            .agent_turn_ledger()
            .turn(&fixture.turn.turn_id)
            .unwrap()
            .state;
        if changed {
            assert_ne!(
                state,
                AgentTurnState::Completed,
                "terminal callback adopted newer source"
            );
            assert!(
                fixture
                    .service
                    .completion_replay_context_for_tests(&fixture.turn.turn_id)
                    .unwrap()
                    .execution_group_is_pending(
                        &mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap()
                    )
            );
        } else {
            assert_eq!(
                state,
                AgentTurnState::Completed,
                "queue={:?}, required_failures={:?}",
                fixture
                    .service
                    .completion_provider_queue_flags_for_tests(&fixture.turn.turn_id),
                fixture
                    .service
                    .completion_required_failures_for_tests(&fixture.turn.turn_id),
            );
        }
    }
}

/// Settles both actual admitted attempts while keeping final result publication
/// outstanding. Native pairing may close, but retirement must still be pending.
fn settle_with_publication_held(
    fixture: &mut CompletionFixture,
) -> mez_agent::ReplayExecutionOwner {
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(true);
    assert!(
        fixture
            .service
            .complete_approved_external_action(fixture.outcome())
            .unwrap()
    );
    let context = fixture
        .service
        .completion_replay_context_for_tests(&fixture.turn.turn_id)
        .unwrap();
    assert!(context.execution_group_is_pending(
        &mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap()
    ));
    assert!(!context.chronology().iter().any(|event| matches!(
        mez_agent::ProviderTranscriptEvent::from_transcript_content(&event.block().content),
        Some(mez_agent::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult { .. })
    )));
    let sibling = fixture.retained().response.action_batch.unwrap().actions[1].clone();
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(false);
    let dispatch = fixture
        .service
        .claim_approved_external_action(&fixture.turn.turn_id, &sibling.id)
        .unwrap()
        .unwrap();
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(true);
    let result = ActionResult::succeeded(
        &fixture.turn,
        &sibling,
        vec!["owned sibling settled".into()],
        None,
    );
    assert!(
        fixture
            .service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: fixture.turn.turn_id.clone(),
                    action_id: sibling.id,
                    attempt: dispatch.attempt,
                    result: Ok(result),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let context = fixture
        .service
        .completion_replay_context_for_tests(&fixture.turn.turn_id)
        .unwrap();
    assert!(context.execution_group_is_pending(
        &mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap()
    ));
    assert_eq!(
        context
            .chronology()
            .iter()
            .filter(|event| matches!(
                mez_agent::ProviderTranscriptEvent::from_transcript_content(&event.block().content),
                Some(mez_agent::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult { .. })
            ))
            .count(),
        1
    );
    assert!(
        !fixture
            .service
            .agent_provider_task_is_pending(&fixture.turn.turn_id)
    );
    fixture
        .service
        .completion_replay_owner_for_tests(&fixture.turn.turn_id)
        .unwrap()
        .clone()
}

/// Actual native result append advances the retained original fence, while
/// publication holds prevent premature release. After the real gates settle,
/// queue admission closes exactly that source and repeated recovery is a no-op.
#[tokio::test]
async fn runtime_completion_replay_retirement_uses_actual_append_fence() {
    let mut fixture = fixture().await;
    let declaration = fixture
        .service
        .completion_replay_owner_for_tests(&fixture.turn.turn_id)
        .unwrap()
        .clone();
    let completed = settle_with_publication_held(&mut fixture);
    assert!(completed.frontier() > declaration.frontier());
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(false);
    assert!(fixture.service.retry_completion_publications() > 0);
    assert!(
        fixture
            .service
            .agent_provider_task_is_pending(&fixture.turn.turn_id)
    );
    let context = fixture
        .service
        .completion_replay_context_for_tests(&fixture.turn.turn_id)
        .unwrap()
        .clone();
    assert!(!context.execution_group_is_pending(
        &mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap()
    ));
    let owner = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new(&fixture.turn.conversation_id).unwrap(),
        context.clone(),
    )
    .unwrap();
    assert!(owner.execution_group_finished(&completed));
    assert_eq!(fixture.service.retry_completion_publications(), 0);
    assert_eq!(
        fixture
            .service
            .completion_replay_context_for_tests(&fixture.turn.turn_id)
            .unwrap(),
        &context
    );
}

/// An unrelated same-group append invalidates the retained original fence.
/// Re-delivering an already committed action result must not refresh that fence
/// from the newer live body and authorize stale-source retirement.
#[tokio::test]
async fn runtime_completion_replay_duplicate_does_not_adopt_newer_frontier() {
    let mut fixture = fixture().await;
    let original = settle_with_publication_held(&mut fixture);
    fixture
        .service
        .agent_turn_contexts_mut()
        .get_mut(&fixture.turn.turn_id)
        .unwrap()
        .append_assistant_event(
            "later source",
            "outside original completion append",
            mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap(),
        )
        .unwrap();
    fixture
        .service
        .append_action_result_context_if_absent(&fixture.turn.turn_id, &fixture.expected)
        .unwrap();
    assert_eq!(
        fixture
            .service
            .completion_replay_owner_for_tests(&fixture.turn.turn_id),
        Some(&original)
    );
    let refusal = fixture
        .service
        .check_completion_replay_source_for_tests(&fixture.turn.turn_id)
        .unwrap_err();
    assert_eq!(refusal.kind(), crate::error::MezErrorKind::Conflict);
    assert_eq!(
        refusal.message(),
        "completion original replay retirement refused: execution closure has a stale owner or source frontier"
    );
    fixture
        .service
        .hold_agent_presentation_installs_for_tests(false);
    fixture.service.retry_completion_publications();
    assert!(
        !fixture
            .service
            .agent_provider_task_is_pending(&fixture.turn.turn_id)
    );
    assert!(
        fixture
            .service
            .completion_replay_context_for_tests(&fixture.turn.turn_id)
            .unwrap()
            .execution_group_is_pending(
                &mez_agent::ContextExecutionGroupId::new(fixture.group.clone()).unwrap()
            )
    );
}

/// A plain or cold-recreated body under the same public turn/CID cannot replace
/// the original live incarnation. Existing complete native pairs and equal
/// public labels do not authorize the old completion to retire a new owner.
#[tokio::test]
async fn runtime_completion_replay_refuses_replacement_incarnations() {
    for cold in [false, true] {
        let mut fixture = fixture().await;
        settle_with_publication_held(&mut fixture);
        let original = fixture
            .service
            .agent_turn_contexts()
            .get(&fixture.turn.turn_id)
            .unwrap()
            .clone();
        let replacement = if cold {
            let owner = ReplayEpochContext::from_owned_context(
                ReplayConversationId::new(&fixture.turn.conversation_id).unwrap(),
                original,
            )
            .unwrap();
            ReplayEpochContext::from_checkpoint(
                ReplayConversationId::new(&fixture.turn.conversation_id).unwrap(),
                owner.checkpoint().unwrap(),
                AgentContext::empty(),
            )
            .unwrap()
            .into_owned_context()
        } else {
            AgentContext::import_durable_blocks(original.blocks().to_vec()).unwrap()
        };
        fixture
            .service
            .agent_turn_contexts_mut()
            .insert(fixture.turn.turn_id.clone(), replacement);
        fixture
            .service
            .hold_agent_presentation_installs_for_tests(false);
        fixture.service.retry_completion_publications();
        assert!(
            !fixture
                .service
                .agent_provider_task_is_pending(&fixture.turn.turn_id)
        );
        assert!(
            fixture
                .service
                .completion_replay_owner_for_tests(&fixture.turn.turn_id)
                .is_some()
        );
    }
}
