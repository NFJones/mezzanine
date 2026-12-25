//! Offline qualification of issue correction through actual provider, actor,
//! and persistence workers. The fake provider supplies only wire responses;
//! every action result and provider continuation is produced by the runtime.

use super::*;
use crate::storage::issues::IssueStore;
use mez_agent::issues::{IssueKind, IssueState, NewIssueRecord};

/// A rejected resolution with a shell sibling must retain the original issue
/// and truthfully settle the unstarted shell before admitting one correction.
/// The fresh notes-only update commits exactly once, without replaying either
/// original action. A third exchange is the ordinary post-success continuation.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_issue_prerequisite_correction_does_not_replay_shell() {
    Box::pin(qualify()).await;
}

async fn qualify() {
    let root = std::env::temp_dir().join(format!(
        "mez-issue-recovery-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    eprintln!("issue recovery fixture: {}", root.display());
    let project = crate::storage::issues::project_key_for_working_directory(&root);
    let store = IssueStore::under_config_root(&root);
    let blocker = store
        .add_issue(
            project.clone(),
            IssueKind::Task,
            "Prerequisite".into(),
            None,
            None,
            10,
        )
        .unwrap();
    let issue = store
        .add_issue_with_dependencies(
            NewIssueRecord {
                project: project.clone(),
                kind: IssueKind::Defect,
                state: Some(IssueState::InProgress),
                priority: 10,
                title: "Dependent".into(),
                body: Some("original body".into()),
                notes: Some("original notes".into()),
                depends_on: vec![blocker.id.clone()],
            },
            11,
        )
        .unwrap();
    let audit = rusqlite::Connection::open(store.path()).unwrap();
    audit
        .execute_batch(
            "CREATE TABLE test_issue_writes (issue_id TEXT NOT NULL);
         CREATE TRIGGER test_count_issue_writes AFTER UPDATE ON issues
         BEGIN INSERT INTO test_issue_writes VALUES (NEW.id); END;",
        )
        .unwrap();
    let writes = || {
        audit
            .query_row("SELECT COUNT(*) FROM test_issue_writes", [], |row| {
                row.get::<_, u32>(0)
            })
            .unwrap()
    };
    let read = || {
        store
            .get_issue(project.clone(), issue.id.clone())
            .unwrap()
            .unwrap()
    };
    let sibling = root.join("shell-sibling");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let first = async_provider_concurrency_read_http_request(&mut stream).await;
        assert!(first.contains("record dependent work"));
        let mixed = serde_json::json!({
            "rationale": "close the issue and record a shell effect",
            "actions": [
                {"type":"issue_update", "id":issue.id, "state":"resolved", "notes":"must roll back"},
                {"type":"shell_command", "summary":"append a sibling effect once", "command":"printf sibling >> shell-sibling"}
            ]
        });
        async_provider_concurrency_write_chat_content_response(
            &mut stream,
            "local-chat-model",
            &mixed.to_string(),
        )
        .await;
        drop(stream);

        let (mut stream, _) = listener.accept().await.unwrap();
        let correction = async_provider_concurrency_read_http_request(&mut stream).await;
        for evidence in [
            "invalid_params",
            "unresolved_prerequisites",
            "blocking_issue_ids",
            blocker.id.as_str(),
            "mutation_applied",
            "notes-only",
            "action_abandoned_not_started",
            "automatic_replay",
        ] {
            assert!(
                correction.contains(evidence),
                "missing {evidence} in correction"
            );
        }
        assert_eq!(read(), issue);
        assert_eq!(writes(), 0);
        assert!(!sibling.exists());
        let notes_only = serde_json::json!({
            "rationale": "record progress without closing the issue",
            "actions": [{"type":"issue_update", "id":issue.id, "notes":"progress recorded"}]
        });
        async_provider_concurrency_write_chat_content_response(
            &mut stream,
            "local-chat-model",
            &notes_only.to_string(),
        )
        .await;
        drop(stream);

        let (mut stream, _) = listener.accept().await.unwrap();
        let after_write = async_provider_concurrency_read_http_request(&mut stream).await;
        assert!(after_write.contains("progress recorded"));
        assert_eq!(writes(), 1);
        assert!(!sibling.exists());
        async_provider_concurrency_write_chat_response(&mut stream, "progress recorded").await;
    };

    let mut service = test_service();
    service.set_config_root(root.clone());
    service.replace_config_layers(vec![ConfigLayer {
        name: "issue-recovery".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: format!(
            "[agents]\naction_failure_retry_limit=1\nshell_mode=\"native\"\nrouting=false\nsession_title_policy=\"objective\"\ndefault_provider=\"local-chat\"\ndefault_model_profile=\"default\"\n[permissions]\nsandbox=\"policy-only\"\n[providers.local-chat]\nkind=\"openai-compatible\"\nbase_url=\"http://{address}/v1\"\nmodels=[\"local-chat-model\"]\ndefault_model=\"local-chat-model\"\n[providers.local-chat.options]\nmaap_output=\"structured_json\"\nstructured_output=\"json_schema\"\n[model_profiles.default]\nprovider=\"local-chat\"\nmodel=\"local-chat-model\"\ncontext_window_tokens=128000\n"
        ),
    }]).unwrap();
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root.join("auth")),
    ));
    let transcript = AgentTranscriptStore::new(root.join("transcripts"));
    service.set_agent_transcript_store(transcript.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process_with_launch_context(Some("cat"), Some(&root), None)
        .unwrap();
    service.set_pane_current_working_directory("%1", root.clone());
    service.permission_policy_mut().set_approval_bypass(true);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let stop = AtomicBool::new(false);
    let provider_stopped = tokio::sync::Notify::new();
    let writer_stop = AtomicBool::new(false);
    let writer_stopped = tokio::sync::Notify::new();
    let provider = Box::pin(async {
        let report = run_async_agent_provider_service(
            &handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(Duration::from_millis(5))
                .unwrap(),
            |_, _| stop.load(Ordering::Acquire),
        )
        .await
        .unwrap();
        provider_stopped.notify_one();
        report
    });
    let writer = Box::pin(async {
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: u64::MAX,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| writer_stop.load(Ordering::Acquire),
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 0);
        writer_stopped.notify_one();
    });
    let client = async {
        let started = handle
            .execute_agent_shell_command(primary, "record dependent work".into())
            .await
            .unwrap();
        assert!(started.contains(r#""state":"running""#), "{started}");
        while handle.agent_turn_is_running("turn-1").await.unwrap() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.store(true, Ordering::Release);
        provider_stopped.notified().await;
        writer_stop.store(true, Ordering::Release);
        writer_stopped.notified().await;
        handle.shutdown().await.unwrap();
    };
    let actor = Box::pin(actor.run());
    let ((), report, (), (), mut exit) = tokio::time::timeout(
        Duration::from_secs(30),
        Box::pin(async { tokio::join!(client, provider, server, writer, actor) }),
    )
    .await
    .unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    assert_eq!(report.executions, 3);
    assert_eq!(
        exit.service.agent_turn_ledger().turns()[0].state,
        mez_agent::AgentTurnState::Completed
    );
    let results = transcript
        .inspect(&conversation)
        .unwrap()
        .into_iter()
        .filter_map(|entry| {
            mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content)
        })
        .filter_map(|event| match event {
            mez_agent::TranscriptContextEvent::ExecutionBlock {
                source: mez_agent::ContextSourceKind::ActionResult,
                content,
                ..
            } => Some(content),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (action, evidence) in [
        ("issue_update", "unresolved_prerequisites"),
        ("issue_update", "progress recorded"),
        ("shell_command", "action_abandoned_not_started"),
    ] {
        assert_eq!(
            results
                .iter()
                .filter(|result| result.contains(action) && result.contains(evidence))
                .count(),
            1,
            "{results:?}"
        );
    }
    assert_eq!(
        results
            .iter()
            .filter(|result| result.contains("shell_command"))
            .count(),
        1
    );
    assert_eq!(writes(), 1);
    assert!(!sibling.exists());
    let corrected = read();
    let mut expected = issue.clone();
    expected.notes = Some("progress recorded".into());
    expected.updated_at_unix_seconds = corrected.updated_at_unix_seconds;
    assert_eq!(corrected, expected);
    assert_eq!(
        store.get_issue(project, blocker.id.clone()).unwrap(),
        Some(blocker)
    );
    drop(audit);
    drop(exit);
    std::fs::remove_dir_all(&root).unwrap();
}
