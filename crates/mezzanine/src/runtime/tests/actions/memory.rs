//! Runtime tests for actions memory behavior.

use super::*;
use mez_agent::memory::MemorySearchRequest;

/// Verifies runtime service owns session memory and clears it on kill.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_service_owns_session_memory_and_clears_it_on_kill() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();

    service
        .upsert_session_memory(MemoryRecord::new_with_defaults(
            "runtime-note",
            mez_agent::memory::MemoryScope::Session {
                session_id: service.session().id.to_string(),
            },
            120,
            120,
            mez_agent::memory::MemorySource::User,
            20,
            "prefer focused regression tests",
        ))
        .unwrap();

    assert_eq!(service.memory_records().len(), 1);
    assert_eq!(
        service
            .session_memory()
            .inspect("runtime-note")
            .unwrap()
            .content,
        "prefer focused regression tests"
    );

    service.kill_session(&primary, true).unwrap();

    assert!(service.memory_records().is_empty());
}

/// Verifies `/compact` opportunistically prunes expired persistent memories
/// before queueing model-backed compaction while preserving non-expired
/// persistent records in both disk and session state. A simulated provider
/// failure also verifies that pending and active background-task state is
/// cleared atomically rather than leaving the pane stuck as memorizing.
#[test]
fn runtime_agent_shell_compact_prunes_expired_persistent_memory_before_queueing() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "compact-prune-memory".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: r#"[memory]
enabled = true
[agents]
default_provider = "openai"
default_model_profile = "compact-prune-test"
[providers.openai]
kind = "openai"
models = ["gpt-compact-prune-test"]
default_model = "gpt-compact-prune-test"
[model_profiles.compact-prune-test]
provider = "openai"
model = "gpt-compact-prune-test"
context_window_tokens = 4500
"#
            .to_string(),
        }])
        .unwrap();
    let config_root = temp_root("runtime-agent-compact-prune-memory");
    service.set_config_root(config_root.clone());
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    let mut expired = mez_agent::memory::MemoryRecord::new_with_defaults(
        "expired-compact-memory".to_string(),
        mez_agent::memory::MemoryScope::Global,
        1,
        1,
        mez_agent::memory::MemorySource::User,
        100,
        "expired compact memory".to_string(),
    );
    expired.expires_at_unix_seconds = Some(2);
    let live = mez_agent::memory::MemoryRecord::new_with_defaults(
        "live-compact-memory".to_string(),
        mez_agent::memory::MemoryScope::Global,
        1,
        1,
        mez_agent::memory::MemorySource::User,
        100,
        "live compact memory".to_string(),
    );
    service.upsert_session_memory(expired.clone()).unwrap();
    service.upsert_session_memory(live.clone()).unwrap();
    store.upsert(expired).unwrap();
    store.upsert(live).unwrap();

    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-compact-prune"));
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "compact-prune".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "compact this transcript".to_string(),
        })
        .unwrap();
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "compact-prune".to_string(),
            sequence: 2,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::Assistant,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "completed transcript result".to_string(),
        })
        .unwrap();
    service.set_agent_transcript_store(transcript_store);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(80, 8).unwrap(), 80).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "compact-prune", 2)
        .unwrap();

    let compact = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"compact-prune","method":"agent/shell/command","params":{"idempotency_key":"compact-prune","input":"/compact"}}"#,
        &primary,
    );

    assert!(compact.contains("state=queued"), "{compact}");
    let persisted_ids = store
        .list()
        .unwrap()
        .into_iter()
        .map(|record| record.id)
        .collect::<Vec<_>>();
    assert!(
        !persisted_ids.iter().any(|id| {
            id == &mez_agent::memory::canonical_memory_uuid("expired-compact-memory")
        }),
        "{persisted_ids:?}"
    );
    assert!(
        persisted_ids
            .iter()
            .any(|id| id == &mez_agent::memory::canonical_memory_uuid("live-compact-memory")),
        "{persisted_ids:?}"
    );
    let session_ids = service
        .memory_records()
        .into_iter()
        .map(|record| record.id)
        .collect::<Vec<_>>();
    assert!(
        !session_ids.iter().any(|id| {
            id == &mez_agent::memory::canonical_memory_uuid("expired-compact-memory")
        }),
        "{session_ids:?}"
    );
    assert!(
        session_ids
            .iter()
            .any(|id| id == &mez_agent::memory::canonical_memory_uuid("live-compact-memory")),
        "{session_ids:?}"
    );
}

/// Verifies `/remember` opportunistically prunes expired persistent memories
/// before queueing model-backed memory generation while preserving non-expired
/// persistent records in both disk and session state.
#[test]
fn runtime_agent_shell_remember_prunes_expired_persistent_memory_before_queueing() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "remember-prune-memory".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: r#"[memory]
enabled = true
[agents]
default_provider = "openai"
default_model_profile = "remember-prune-test"
[providers.openai]
kind = "openai"
models = ["gpt-remember-prune-test"]
default_model = "gpt-remember-prune-test"
[model_profiles.remember-prune-test]
provider = "openai"
model = "gpt-remember-prune-test"
context_window_tokens = 4500
"#
            .to_string(),
        }])
        .unwrap();
    let config_root = temp_root("runtime-agent-remember-prune-memory");
    service.set_config_root(config_root.clone());
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    let mut expired = mez_agent::memory::MemoryRecord::new_with_defaults(
        "expired-remember-memory".to_string(),
        mez_agent::memory::MemoryScope::Global,
        1,
        1,
        mez_agent::memory::MemorySource::User,
        100,
        "expired remember memory".to_string(),
    );
    expired.expires_at_unix_seconds = Some(2);
    let live = mez_agent::memory::MemoryRecord::new_with_defaults(
        "live-remember-memory".to_string(),
        mez_agent::memory::MemoryScope::Global,
        1,
        1,
        mez_agent::memory::MemorySource::User,
        100,
        "live remember memory".to_string(),
    );
    service.upsert_session_memory(expired.clone()).unwrap();
    service.upsert_session_memory(live.clone()).unwrap();
    store.upsert(expired).unwrap();
    store.upsert(live).unwrap();

    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(80, 8).unwrap(), 80).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let remember = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"remember-prune","method":"agent/shell/command","params":{"idempotency_key":"remember-prune","input":"/remember Keep the release checklist current."}}"#,
        &primary,
    );

    assert!(remember.contains("state=queued"), "{remember}");
    let persisted_ids = store
        .list()
        .unwrap()
        .into_iter()
        .map(|record| record.id)
        .collect::<Vec<_>>();
    assert!(
        !persisted_ids.iter().any(|id| {
            id == &mez_agent::memory::canonical_memory_uuid("expired-remember-memory")
        }),
        "{persisted_ids:?}"
    );
    assert!(
        persisted_ids
            .iter()
            .any(|id| id == &mez_agent::memory::canonical_memory_uuid("live-remember-memory")),
        "{persisted_ids:?}"
    );
    let session_ids = service
        .memory_records()
        .into_iter()
        .map(|record| record.id)
        .collect::<Vec<_>>();
    assert!(
        !session_ids.iter().any(|id| {
            id == &mez_agent::memory::canonical_memory_uuid("expired-remember-memory")
        }),
        "{session_ids:?}"
    );
    assert!(
        session_ids
            .iter()
            .any(|id| id == &mez_agent::memory::canonical_memory_uuid("live-remember-memory")),
        "{session_ids:?}"
    );
    assert!(service.agent_is_remembering("%1"));
    assert_eq!(service.pending_agent_remember_tasks(), vec!["%1"]);
    assert!(
        service
            .apply_agent_remember_failed_event("%1", "simulated provider failure")
            .unwrap()
    );
    assert!(!service.agent_is_remembering("%1"));
    assert!(service.pending_agent_remember_tasks().is_empty());
    assert!(
        !service
            .apply_agent_remember_failed_event("%1", "duplicate failure")
            .unwrap()
    );
}

/// Verifies `/remember` costs remain auxiliary and do not replace the latest
/// execution request's context measurement.
#[test]
fn runtime_agent_remember_usage_does_not_replace_execution_context_usage() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-agent-remember-usage");
    service.set_config_root(config_root);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "remember-usage-history", 1)
        .unwrap();
    let (_, mut profile) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    profile
        .provider_options
        .insert("context_window_tokens".to_string(), "2000".to_string());
    let execution_usage = mez_agent::ModelTokenUsage {
        input_tokens: 1_200,
        output_tokens: 20,
        reasoning_tokens: 5,
        cached_input_tokens: Some(100),
        cache_write_input_tokens: None,
    };
    service.record_agent_provider_token_usage_with_profile(
        "%1",
        execution_usage,
        execution_usage,
        Some(&profile),
    );

    let queued = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"remember-usage","method":"agent/shell/command","params":{"idempotency_key":"remember-usage","input":"/remember Keep release checklists current."}}"#,
        &primary,
    );
    assert!(queued.contains("state=queued"), "{queued}");
    let task = service
        .take_pending_agent_remember_task("%1")
        .expect("queued remember task should be available before completion");
    let observation_id = task.observation_id.clone();
    service.claim_agent_remember_task_state("%1", task, None);
    let remember_usage = mez_agent::ModelTokenUsage {
        input_tokens: 40,
        output_tokens: 5,
        reasoning_tokens: 1,
        cached_input_tokens: Some(4),
        cache_write_input_tokens: None,
    };
    let mut response = runtime_test_compaction_response(
        r#"{"memories":[{"kind":"fact","summary":"release checklist","content":"Keep release checklists current."}]}"#,
    );
    response.usage = remember_usage;
    let completion = crate::runtime::AgentRememberEvent::Completed {
        pane_id: "%1".into(),
        observation_id,
        response: Box::new(response),
    };
    assert!(
        service
            .apply_agent_remember_transition(completion.clone())
            .unwrap()
            .applied
    );
    let original_records = service.memory_records();
    assert_eq!(original_records.len(), 1);
    assert!(
        !service
            .apply_agent_remember_transition(completion)
            .unwrap()
            .applied
    );
    assert_eq!(service.memory_records(), original_records);
    assert_eq!(
        service
            .agent_latest_request_usage("remember-usage-history")
            .expect("remember usage must not replace the execution sample")
            .usage,
        execution_usage
    );
    assert!(
        service
            .agent_context_usage_snapshot("remember-usage-history")
            .is_some(),
        "remember must preserve the active execution context measurement"
    );
    let usage_by_model = service.agent_token_usage_for_conversation("remember-usage-history");
    let accumulated = usage_by_model
        .get(&mez_agent::ModelTokenUsageKey::new(
            &profile.provider,
            &profile.model,
        ))
        .expect("execution and remember usage must remain accounted");
    assert_eq!(
        accumulated.input_tokens,
        execution_usage.input_tokens + remember_usage.input_tokens
    );
    assert_eq!(
        accumulated.output_tokens,
        execution_usage.output_tokens + remember_usage.output_tokens
    );
}

/// Manual compaction publishes a typed head with exact recent referents. The
/// original public regression name remains stable; optional Memory records and
/// physical display counts cannot supply replay authority or replace its receipt.
#[test]
fn runtime_agent_shell_compact_summarizes_transcript_into_memory_context() {
    let (mut service, store, turn) = crate::test_support::compaction_source::recovery_source(
        test_runtime_service(),
        temp_root("runtime-agent-compact"),
        &format!(
            "summarize release plan api_key sk-secret {}",
            "summary-word ".repeat(10_000)
        ),
        "ORIGINAL_RECENT_RELEASE_REFERENT",
        2,
    );
    let profile = service.agent_turn_model_profile(&turn).unwrap().clone();
    crate::test_support::compaction_source::complete_task(
        &mut service,
        &turn,
        "LATEST_COMPLETED_RELEASE_TASK",
        mez_agent::ProviderApiCompatibility::OpenAiResponses,
    );
    let conversation = service
        .agent_turn_ledger()
        .turn(&turn)
        .unwrap()
        .conversation_id
        .clone();
    let usage = mez_agent::ModelTokenUsage {
        input_tokens: 1_200,
        output_tokens: 20,
        reasoning_tokens: 5,
        cached_input_tokens: Some(100),
        cache_write_input_tokens: None,
    };
    service.record_agent_provider_token_usage_with_profile("%1", usage, usage, Some(&profile));
    let audit = store.inspect(&conversation).unwrap();
    let primary = service
        .session
        .clients()
        .iter()
        .find(|client| service.session.is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let compact = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"compact","method":"agent/shell/command","params":{"idempotency_key":"compact","input":"/compact"}}"#,
        &primary,
    );
    assert!(compact.contains(r#""kind":"mutated""#), "{compact}");
    assert!(compact.contains("state=queued"), "{compact}");
    assert!(service.agent_is_compacting("%1"));
    complete_runtime_test_compaction(&mut service, "%1", "summarize release plan\n[redacted]");
    // Inference alone cannot install a head or reset the execution sample.
    assert!(service.agent_latest_request_usage(&conversation).is_some());
    let completion =
        crate::test_support::compaction_publication::execute_pending_publication(&mut service);
    assert!(
        service
            .apply_replay_epoch_completion(completion)
            .unwrap()
            .applied
    );
    assert!(service.agent_latest_request_usage(&conversation).is_none());
    assert!(
        service
            .agent_context_usage_snapshot(&conversation)
            .is_none()
    );
    assert_eq!(store.inspect(&conversation).unwrap(), audit);

    let history = crate::runtime::execute_runtime_agent_prompt_history_work(
        service.prepare_runtime_agent_prompt_history_work("%1"),
    )
    .unwrap();
    let owner = history.replay_owner().unwrap().unwrap();
    assert_eq!(owner.revision().get(), 1);
    let head = owner.context().chronology().first().unwrap();
    assert_eq!(head.block().source, ContextSourceKind::CompactionPrefix);
    assert_eq!(head.block().content, "summarize release plan\n[redacted]");
    assert!(
        owner
            .context()
            .blocks()
            .iter()
            .any(|block| { block.content.contains("ORIGINAL_RECENT_RELEASE_REFERENT") })
    );
    assert!(
        !owner
            .context()
            .blocks()
            .iter()
            .any(|block| block.content.contains("sk-secret"))
    );

    let metadata = store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    let metadata = metadata
        .iter()
        .find(|row| row.conversation_id == conversation)
        .unwrap();
    assert!(metadata.latest_request_usage.is_none());
    assert!(metadata.context_usage_snapshot.is_none());
    let next = service
        .start_agent_prompt_turn("%1", "continue after compaction")
        .unwrap();
    let context = &service.agent_turn_contexts()[&next.turn_id];
    for original in owner.context().chronology() {
        assert!(context.chronology().iter().any(|event| {
            event.record() == original.record() && event.block() == original.block()
        }));
    }
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| {
                block.source == ContextSourceKind::CompactionPrefix
                    && block.content == "summarize release plan\n[redacted]"
            })
            .count(),
        1
    );
}

/// Verifies provider context receives only the active conversation compaction
/// memory automatically with explicit prefix-summary provenance.
///
/// Generic session memory should not be injected into every provider request
/// once transcript replay and compaction summaries already represent the active
/// conversation.
#[test]
fn runtime_agent_context_injects_only_active_compact_memory() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "as1", 0)
        .unwrap();
    service
        .upsert_session_memory(MemoryRecord::new_with_defaults(
            "runtime-note",
            mez_agent::memory::MemoryScope::Session {
                session_id: service.session().id.to_string(),
            },
            1,
            1,
            mez_agent::memory::MemorySource::User,
            255,
            "generic memory should not be automatic context",
        ))
        .unwrap();
    service
        .upsert_session_memory(MemoryRecord::new_with_defaults(
            "compact-other",
            mez_agent::memory::MemoryScope::Pane {
                session_id: service.session().id.to_string(),
                pane_id: "%1".to_string(),
            },
            2,
            2,
            mez_agent::memory::MemorySource::Agent,
            255,
            "other compaction should not leak",
        ))
        .unwrap();
    service
        .upsert_session_memory(MemoryRecord::new_with_defaults(
            "compact-as1",
            mez_agent::memory::MemoryScope::Pane {
                session_id: service.session().id.to_string(),
                pane_id: "%1".to_string(),
            },
            3,
            3,
            mez_agent::memory::MemorySource::Agent,
            128,
            "active compact summary",
        ))
        .unwrap();

    let context = service
        .agent_context_for_pane_prompt("%1", "continue", 0)
        .unwrap();
    let memory_blocks = context
        .blocks()
        .iter()
        .filter(|block| block.source.is_memory())
        .collect::<Vec<_>>();

    assert_eq!(memory_blocks.len(), 1, "{memory_blocks:?}");
    assert_eq!(memory_blocks[0].source, ContextSourceKind::CompactionPrefix);
    assert!(
        memory_blocks.iter().any(|block| block
            .label
            .contains(&mez_agent::memory::canonical_memory_uuid("compact-as1"))
            && block.content.contains("active compact summary")),
        "{memory_blocks:?}"
    );
    assert!(
        context
            .blocks()
            .iter()
            .all(|block| !block.content.contains("generic memory"))
    );
    assert!(
        context
            .blocks()
            .iter()
            .all(|block| !block.content.contains("other compaction"))
    );

    let captured = service.prepare_runtime_agent_prompt_history_work("%1");
    let updated = service
        .session_memory()
        .inspect("compact-as1")
        .unwrap()
        .with_content("replacement compact summary", 4);
    service.upsert_session_memory(updated).unwrap();
    let fresh = service.prepare_runtime_agent_prompt_history_work("%1");
    assert!(service.delete_session_memory("compact-as1").unwrap());
    let absent = service.prepare_runtime_agent_prompt_history_work("%1");

    let expected_label = format!(
        "memory {} (pane {}/%1)",
        mez_agent::memory::canonical_memory_uuid("compact-as1"),
        service.session().id,
    );
    for (work, content) in [
        (captured, Some("active compact summary")),
        (fresh, Some("replacement compact summary")),
        (absent, None),
    ] {
        let history = crate::runtime::execute_runtime_agent_prompt_history_work(work).unwrap();
        let expected: Vec<_> = content
            .map(|content| {
                mez_agent::ContextBlock::reference_event(
                    ContextSourceKind::CompactionPrefix,
                    &expected_label,
                    content,
                )
            })
            .into_iter()
            .collect();
        assert_eq!(history.blocks, expected);
    }
}

/// Verifies that `/compact` is explicit when there is no transcript content to
/// compact and that the empty path does not create a misleading memory record.
#[test]
fn runtime_agent_shell_compact_reports_empty_transcript_without_memory() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let compact = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"compact-empty","method":"agent/shell/command","params":{"idempotency_key":"compact-empty","input":"/compact"}}"#,
        &primary,
    );

    assert!(compact.contains(r#""kind":"display""#), "{compact}");
    assert!(compact.contains(r#""command":"compact""#), "{compact}");
    assert!(
        compact.contains("compacted=false reason=no-transcript-entries"),
        "{compact}"
    );
    assert!(compact.contains("source=model-compact"), "{compact}");
    assert!(service.memory_records().is_empty());
}

/// Verifies runtime memory actions append audit records that name the action
/// and preserve compact argument metadata without storing raw freeform text.
///
/// This regression keeps memory search and store behavior aligned with other
/// runtime-owned action families so operators can diagnose what executed from
/// the audit log alone.
#[test]
fn runtime_executes_memory_actions_and_audits_action_arguments() {
    let mut service = test_runtime_service();
    let audit_root = temp_root("runtime-memory-audit");
    let audit_path = audit_root.join("audit.jsonl");
    let config_root = temp_root("runtime-memory-action-config");
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    store
        .upsert(mez_agent::memory::MemoryRecord::new_with_defaults(
            "seed-memory".to_string(),
            mez_agent::memory::MemoryScope::Project {
                root: crate::security::project::discover_project_root(
                    &std::env::current_dir().unwrap(),
                )
                .to_string_lossy()
                .into_owned(),
            },
            1,
            1,
            mez_agent::memory::MemorySource::User,
            50,
            "prompt cache details".to_string(),
        ))
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-memory-turn","input":"use memory"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let search = mez_agent::AgentAction {
        id: "mem-search".to_string(),

        payload: mez_agent::AgentActionPayload::MemorySearch {
            query: "prompt cache".to_string(),
            limit: Some(3),
        },
    };
    let store_action = mez_agent::AgentAction {
        id: "mem-store".to_string(),

        payload: mez_agent::AgentActionPayload::MemoryStore {
            kind: "research".to_string(),
            priority: Some(80),
            scope: Some("project".to_string()),
            keywords: vec!["prompt".to_string(), "research".to_string()],
            content: "remember prompt cache research findings".to_string(),
            expires_in_days: Some(7),
        },
    };
    let mut execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture("turn-1"),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "using memory".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![search.clone(), store_action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![
            mez_agent::ActionResult {
                protocol: "maap/1".to_string(),
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                action_id: search.id.clone(),
                action_type: "memory_search",
                status: ActionStatus::Running,
                content: Vec::new(),
                structured_content_json: None,
                permission_evaluation: None,
                is_error: false,
                error: None,
            },
            mez_agent::ActionResult {
                protocol: "maap/1".to_string(),
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                action_id: store_action.id.clone(),
                action_type: "memory_store",
                status: ActionStatus::Running,
                content: Vec::new(),
                structured_content_json: None,
                permission_evaluation: None,
                is_error: false,
                error: None,
            },
        ],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };

    service
        .execute_running_memory_actions_for_turn(&turn, &mut execution)
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    assert_eq!(execution.action_results[0].status, ActionStatus::Succeeded);
    assert_eq!(execution.action_results[1].status, ActionStatus::Succeeded);

    let records = fs::read_to_string(&audit_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| record["action"] == "runtime_memory_action")
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 2, "{records:?}");

    let search_record = records
        .iter()
        .find(|record| record["metadata"]["action_id"] == "mem-search")
        .unwrap();
    assert_eq!(search_record["metadata"]["action_type"], "memory_search");
    assert_eq!(search_record["metadata"]["limit"], "3");
    assert_eq!(search_record["metadata"]["query_bytes"], "12");
    assert!(search_record["metadata"].get("query_sha256").is_some());

    let store_record = records
        .iter()
        .find(|record| record["metadata"]["action_id"] == "mem-store")
        .unwrap();
    assert_eq!(store_record["metadata"]["action_type"], "memory_store");
    assert_eq!(store_record["metadata"]["kind"], "research");
    assert_eq!(store_record["metadata"]["priority"], "80");
    assert_eq!(store_record["metadata"]["scope"], "project");
    assert_eq!(store_record["metadata"]["keyword_count"], "2");
    assert_eq!(store_record["metadata"]["content_bytes"], "39");
    assert_eq!(store_record["metadata"]["expires_in_days"], "7");
    assert!(store_record["metadata"].get("content_sha256").is_some());
    let _ = fs::remove_dir_all(audit_root);
}

/// Verifies model-authored memory stores reject episodic and scratch kinds at
/// runtime even if a malformed provider output bypasses the provider schema.
///
/// This regression keeps the runtime fail-closed with the model-facing schema:
/// transient transcript summaries and scratch notes must not be persisted as
/// durable memory records from ordinary `memory_store` actions.
#[test]
fn runtime_memory_store_rejects_episode_and_scratch_kinds() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-memory-kind-config");
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-memory-kind-turn","input":"store memory"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let actions = ["episode", "scratch"]
        .into_iter()
        .map(|kind| mez_agent::AgentAction {
            id: format!("mem-{kind}"),

            payload: mez_agent::AgentActionPayload::MemoryStore {
                kind: kind.to_string(),
                priority: Some(50),
                scope: Some("project".to_string()),
                keywords: Vec::new(),
                content: "temporary turn note".to_string(),
                expires_in_days: None,
            },
        })
        .collect::<Vec<_>>();
    let mut execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture("turn-1"),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "using memory".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: actions.clone(),
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: actions
            .iter()
            .map(|action| mez_agent::ActionResult {
                protocol: "maap/1".to_string(),
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                action_id: action.id.clone(),
                action_type: "memory_store",
                status: ActionStatus::Running,
                content: Vec::new(),
                structured_content_json: None,
                permission_evaluation: None,
                is_error: false,
                error: None,
            })
            .collect(),
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };

    service
        .execute_running_memory_actions_for_turn(&turn, &mut execution)
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    for result in &execution.action_results {
        assert_eq!(result.status, ActionStatus::Failed);
        let error = result.error.as_ref().expect("memory store should fail");
        assert!(
            error
                .message
                .contains("memory_store kind must be preference, fact, procedure, documentation, research, or warning"),
            "{result:?}"
        );
    }
    let store =
        crate::storage::memory::PersistentMemoryStore::under_config_root(config_root.clone());
    let records = store
        .search(&MemorySearchRequest {
            query: Some("temporary".to_string()),
            scope: None,
            kind: None,
            state: None,
            source: None,
            limit: 10,
        })
        .unwrap();
    assert!(records.is_empty(), "{records:?}");
    let _ = fs::remove_dir_all(config_root);
}

/// Verifies failed runtime memory actions tell the model to continue without
/// retrying memory.
///
/// This regression keeps runtime-fed memory rejection text aligned with the
/// prompt guidance so a failed memory action nudges the model toward direct
/// evidence instead of looping on memory again.
#[test]
fn runtime_memory_disabled_failure_tells_model_to_continue_without_retrying_memory() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-memory-disabled-config");
    service.set_config_root(config_root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[memory]\nenabled = false\n".to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-memory-disabled-turn","input":"use memory"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "mem-search".to_string(),

        payload: mez_agent::AgentActionPayload::MemorySearch {
            query: "prompt cache".to_string(),
            limit: Some(3),
        },
    };
    let mut execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture("turn-1"),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "using memory".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult {
            protocol: "maap/1".to_string(),
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            action_id: action.id.clone(),
            action_type: "memory_search",
            status: ActionStatus::Running,
            content: Vec::new(),
            structured_content_json: None,
            permission_evaluation: None,
            is_error: false,
            error: None,
        }],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };

    service
        .execute_running_memory_actions_for_turn(&turn, &mut execution)
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    let error = execution.action_results[0]
        .error
        .as_ref()
        .expect("memory search should fail when memory is disabled");
    assert_eq!(error.code, "memory_disabled");
    assert!(
        error
            .message
            .contains("continue with current action results, MCP, shell, web, or a bounded report instead of retrying memory actions"),
        "{error:?}"
    );
    let _ = fs::remove_dir_all(config_root);
}
