//! Model transport success must not make a rejected memory proposal service-fatal.

use super::*;

struct RememberFixtureRoot(std::path::PathBuf);

#[derive(Clone, Copy)]
enum StorageFault {
    None,
    RefuseOpen,
    RefuseSecondWrite,
    SkipSecondWrite,
    LoseCommitAck,
}

impl Drop for RememberFixtureRoot {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!(
                "remember fixture cleanup failed at {}: {error}",
                self.0.display()
            );
        }
    }
}

#[tokio::test]
async fn rejected_memory_proposal_keeps_provider_available_for_sibling() {
    for (proposal, diagnostic) in [
        (
            r#"{"memories":[]}"#,
            "did not contain any acceptable memories",
        ),
        ("{", "response was not strict JSON"),
        (r#"{"memories":null}"#, "must contain a memories array"),
        (
            r#"{"memories":[{"summary":"valid","content":"fixture fact"},null]}"#,
            "candidate must be an object",
        ),
    ] {
        remember_proposal_and_sibling(
            Some(proposal),
            "remember proposal rejected:",
            diagnostic,
            None,
            StorageFault::None,
        )
        .await;
    }
}

#[tokio::test]
async fn valid_memory_proposal_is_durable_and_keeps_provider_available_for_sibling() {
    remember_proposal_and_sibling(
        Some(r#"{"memories":[{"summary":"fixture fact","content":"Keep the fixture fact."}]}"#),
        "memorized durable context",
        "memorized durable context",
        Some("Keep the fixture fact."),
        StorageFault::None,
    )
    .await;
}

#[tokio::test]
async fn memory_write_refusal_keeps_provider_available_for_sibling() {
    remember_proposal_and_sibling(
        Some(r#"{"memories":[{"summary":"first","content":"first fixture fact"},{"summary":"second","content":"second fixture fact"}]}"#),
        "remember storage failed:",
        "fixture memory write refused",
        None,
        StorageFault::RefuseSecondWrite,
    )
    .await;
}

#[tokio::test]
async fn skipped_memory_write_rolls_back_and_keeps_provider_available() {
    remember_proposal_and_sibling(
        Some(r#"{"memories":[{"summary":"first","content":"first fixture fact"},{"summary":"second","content":"second fixture fact"}]}"#),
        "remember storage failed:",
        "memory write affected 0 rows",
        None,
        StorageFault::SkipSecondWrite,
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn unconfirmed_memory_commit_keeps_original_records_and_provider_service() {
    remember_proposal_and_sibling(
        Some(r#"{"memories":[{"summary":"fixture fact","content":"Committed before acknowledgment."}]}"#),
        "remember storage outcome uncertain:",
        "fixture lost memory commit acknowledgment",
        Some("Committed before acknowledgment."),
        StorageFault::LoseCommitAck,
    )
    .await;
}

#[tokio::test]
async fn memory_store_open_refusal_keeps_provider_available_for_sibling() {
    remember_proposal_and_sibling(
        Some(r#"{"memories":[{"summary":"fixture fact","content":"Never written."}]}"#),
        "remember storage failed:",
        "unable to open database file",
        None,
        StorageFault::RefuseOpen,
    )
    .await;
}

#[tokio::test]
async fn failed_remember_request_keeps_provider_available_for_sibling() {
    remember_proposal_and_sibling(
        None,
        "remember failed during provider request:",
        "fixture request refused",
        None,
        StorageFault::None,
    )
    .await;
}

async fn remember_proposal_and_sibling(
    proposal: Option<&str>,
    witness: &str,
    diagnostic: &str,
    expected: Option<&str>,
    storage_fault: StorageFault,
) {
    let path = std::env::temp_dir().join(format!(
        "mez-remember-loopback-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&path).unwrap();
    let root = RememberFixtureRoot(path);
    std::fs::create_dir(root.0.join("macros")).unwrap();
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&root.0);
    let trigger = match storage_fault {
        StorageFault::RefuseSecondWrite => Some("RAISE(ABORT, 'fixture memory write refused')"),
        StorageFault::SkipSecondWrite => Some("RAISE(IGNORE)"),
        _ => None,
    };
    if let Some(trigger) = trigger {
        assert!(store.list().unwrap().is_empty());
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER refuse_second_fixture_memory BEFORE INSERT ON memory_records
                 WHEN NEW.content LIKE '%second fixture fact%'
                 BEGIN SELECT {trigger}; END;",
            ))
            .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let size = Size::new(120, 30).unwrap();
    let mut service = test_service_with_event_log();
    service.set_config_root(root.0.clone());
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root.0),
    ));
    let usage_store = crate::storage::token_usage::TokenUsageStore::under_config_root(&root.0);
    usage_store.initialize(1).unwrap();
    service.set_token_usage_store(usage_store);
    let transcripts = root.0.join("transcripts");
    std::fs::create_dir(&transcripts).unwrap();
    service.set_agent_transcript_store(AgentTranscriptStore::new(transcripts));
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "remember-loopback".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                r#"[agents]
routing = false
session_title_policy = "first_prompt"
default_provider = "local-chat"
default_model_profile = "default"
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
    let primary = service
        .attach_primary("remember-fixture", true, size, 10)
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .split_pane_with_process(&primary, SplitDirection::Vertical, Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%2")
        .unwrap();

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let actor = tokio::spawn(actor.run());
    let stop = AtomicBool::new(false);
    let exchanges = std::cell::Cell::new(0);
    let phase = std::cell::Cell::new("submit remember");
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = async_provider_concurrency_read_http_request(&mut stream).await;
        assert!(request.contains("generated memory source"));
        if matches!(storage_fault, StorageFault::RefuseOpen) {
            // Admission can prune the store before the request. Remove only
            // its generated fixture database and obstruct the exact target.
            if store.path().is_file() {
                std::fs::remove_file(store.path()).unwrap();
            }
            std::fs::create_dir(store.path()).unwrap();
        }
        if matches!(storage_fault, StorageFault::LoseCommitAck) {
            crate::storage::memory::lose_remember_commit_ack_for_tests(store.path().to_owned());
        }
        if let Some(proposal) = proposal {
            async_provider_concurrency_write_chat_response(&mut stream, proposal).await;
        } else {
            async_provider_concurrency_write_chat_error_response(
                &mut stream,
                400,
                r#"{"error":{"message":"fixture request refused"}}"#,
            )
            .await;
        }
        exchanges.set(1);
        drop(stream);
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = async_provider_concurrency_read_http_request(&mut stream).await;
        assert!(request.contains("sibling after memory rejection"));
        async_provider_concurrency_write_chat_response(&mut stream, "sibling completed").await;
        exchanges.set(2);
    };
    let client = async {
        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %1".into())
            .await
            .unwrap();
        let result = handle
            .execute_agent_shell_command(
                primary.clone(),
                "/remember generated memory source".into(),
            )
            .await
            .unwrap();
        assert!(result.contains("memorizing=true"), "{result}");
        phase.set("observe remember result");
        wait_for_text(&handle, size, witness).await;
        if matches!(storage_fault, StorageFault::RefuseOpen) {
            std::fs::remove_dir(store.path()).unwrap();
        }
        if matches!(storage_fault, StorageFault::LoseCommitAck) {
            let refusal = handle
                .execute_agent_shell_command(primary.clone(), "/remember do not replay".into())
                .await
                .unwrap();
            let refusal: serde_json::Value = serde_json::from_str(&refusal).unwrap();
            assert_eq!(refusal["pane_id"], "%1", "{refusal}");
            assert_eq!(refusal["kind"], "display", "{refusal}");
            assert!(
                refusal["body"].as_str().unwrap().contains(witness),
                "{refusal}"
            );
        }
        phase.set("submit sibling");
        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %2".into())
            .await
            .unwrap();
        let sibling = handle
            .execute_agent_shell_command(primary, "sibling after memory rejection".into())
            .await
            .unwrap();
        let sibling: serde_json::Value = serde_json::from_str(&sibling).unwrap();
        assert_eq!(sibling["pane_id"], "%2", "{sibling}");
        assert_eq!(sibling["kind"], "turn_started", "{sibling}");
        let turn = sibling["turn"]["id"].as_str().unwrap();
        phase.set("observe sibling completion");
        while handle
            .provider_turn_state_and_ownership_for_tests(turn)
            .await
            .unwrap()
            .0
            != Some(mez_agent::AgentTurnState::Completed)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        phase.set("join services");
    };
    let persistence = run_async_persistence_side_effect_service(
        &handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: u64::MAX,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| stop.load(Ordering::SeqCst),
    );
    let provider = run_async_agent_provider_service(
        &handle,
        AsyncAgentProviderServiceConfig::new(1)
            .unwrap()
            .with_idle_interval(Duration::from_millis(5))
            .unwrap(),
        |_, _| stop.load(Ordering::SeqCst),
    );
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        let (provider, persistence, ()) = tokio::try_join!(provider, persistence, async {
            tokio::join!(server, client);
            stop.store(true, Ordering::SeqCst);
            Ok(())
        })?;
        Ok::<_, crate::MezError>((provider, persistence))
    })
    .await;
    handle.shutdown().await.unwrap();
    let mut exit = actor.await.unwrap();
    let remember_screen = exit.service.pane_screen("%1").map(|screen| {
        screen
            .normal_content_lines()
            .iter()
            .map(|line| line.trim_start_matches('│').trim())
            .collect::<Vec<_>>()
            .join(" ")
    });
    exit.service.terminate_all_pane_processes().unwrap();
    let (report, persistence) = outcome
        .unwrap_or_else(|_| {
            let sibling_screen = exit.service.pane_screen("%2")
                .map(|screen| screen.normal_content_lines().join(" "));
            let turns = exit.service.agent_turn_ledger().turns();
            let ownership = turns.first().map(|turn| exit.service.provider_ownership_for_tests(&turn.turn_id));
            panic!("provider workflow stalled at {} after {} wire responses; turns: {turns:?}; pending/claimed: {ownership:?}; eligible: {}; remember screen: {remember_screen:?}; sibling screen: {sibling_screen:?}", phase.get(), exchanges.get(), exit.service.pending_agent_provider_tasks().len());
        })
        .expect("memory rejection stopped a shared service");
    assert_eq!(exchanges.get(), 2);
    assert_eq!(report.executions, 1 + u64::from(proposal.is_some()));
    assert_eq!(
        persistence.failed,
        0,
        "{:?}",
        exit.service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::AllPrimaries)
            .into_iter()
            .map(|event| event.payload)
            .filter(|payload| payload.contains(r#""state":"failed""#))
            .collect::<Vec<_>>()
    );
    assert!(!exit.service.agent_is_remembering("%1"));
    assert!(
        remember_screen.as_deref().unwrap().contains(diagnostic),
        "{remember_screen:?}"
    );
    let session_records = exit.service.memory_records();
    let durable_records = store.list_read_only().unwrap().unwrap_or_default();
    if let Some(content) = expected {
        assert_eq!(durable_records.len(), 1);
        assert!(durable_records[0].content.contains(content));
        if matches!(storage_fault, StorageFault::LoseCommitAck) {
            let write = exit
                .service
                .uncertain_remember_write_for_tests("%1")
                .unwrap();
            assert_eq!(write.records, durable_records);
            assert_eq!(write.store, store);
            assert_eq!(write.conversation_id, conversation);
            assert!(session_records.is_empty());
        } else {
            assert_eq!(session_records, durable_records);
        }
    } else {
        assert!(session_records.is_empty());
        assert!(durable_records.is_empty());
    }
    let usage = exit
        .service
        .agent_token_usage_for_conversation(&conversation);
    if proposal.is_some() {
        assert_eq!(usage.len(), 1);
        let usage = usage.values().next().unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (3, 2));
    } else {
        assert!(usage.is_empty(), "{usage:?}");
    }
    let turns = exit.service.agent_turn_ledger().turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].pane_id, "%2");
    assert_eq!(turns[0].state, mez_agent::AgentTurnState::Completed);
}

async fn wait_for_text(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    size: Size,
    text: &str,
) {
    loop {
        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                size,
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        if view.lines.iter().any(|line| line.contains(text)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
