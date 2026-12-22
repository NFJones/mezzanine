//! DDG final classification through real deferred-action settlement.
//!
//! The adapter uses an offline response fixture. The runtime supplies actual
//! action/attempt ownership, provisional rendering, sibling settlement, and
//! model correction; response HTML supplies no authority or runtime identity.
//! The original service remains outside the caught scenario, so assertion
//! panics cannot bypass independent native/selector cleanup and owner checks.

use super::*;
use crate::integrations::http::AsyncProviderHttpTransport;
use futures_util::FutureExt;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Supplies one pending response with a complete-looking provisional anchor.
#[derive(Default)]
struct PendingSearchResponse(AtomicUsize);

impl AsyncProviderHttpTransport for PendingSearchResponse {
    fn send_async<'a>(
        &'a self,
        _request: &'a mez_agent::ProviderHttpRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = mez_agent::ProviderHttpResult<mez_agent::ProviderHttpResponse>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(mez_agent::ProviderHttpResponse {
                status_code: 202,
                headers: Default::default(),
                body: "<a class=\"result__a\" href=\"https://example.test/provisional\">PROVISIONAL_DDG_HIT</a>".into(),
            })
        })
    }
}

/// A complete-looking streamed hit cannot promote a pending search to success.
/// Its final failure removes provisional rows, retires the exact attempt and
/// revision, preserves the successful fetch sibling, and queues one correction
/// containing both results without retrying either external action.
#[tokio::test]
async fn runtime_unusable_ddg_result_retires_progress_and_preserves_sibling_correction() {
    Box::pin(run_ddg_settlement_scenario(None)).await;
}

/// The completed search owns its actual result even when audit denies append.
#[tokio::test]
async fn issued_search_required_disabled_audit_refusal_stays_local() {
    Box::pin(run_ddg_settlement_scenario(Some(AuditFault::Disabled))).await;
}

/// Unlike pre-append policy refusal, an entered append may compromise the
/// shared writer. An explicit sibling claim must return that retained error.
#[tokio::test]
async fn issued_search_append_io_failure_remains_a_claim_error() {
    Box::pin(run_ddg_settlement_scenario(Some(AuditFault::AppendIo))).await;
}

/// The real provider driver must reap the issued search and keep the same
/// initialized control connection live when the completion audit is refused.
#[test]
fn supervised_issued_search_audit_refusal_stays_local() {
    let mut exercise = heap_pinned_supervised_search_refusal();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(exercise.as_mut());
}

#[inline(never)]
fn heap_pinned_supervised_search_refusal()
-> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(supervised_search_refusal())
}

async fn supervised_search_refusal() {
    use crate::host::async_runtime::{
        AsyncRuntimeSessionActor, reap_ordinary_external_worker_for_tests,
    };
    use crate::security::audit::{AuditConfig, AuditLog};
    use std::{sync::Arc, time::Duration};

    let mut service = test_runtime_service();
    // This fixture exercises HTTP and the actor, not a pane process. Keep the
    // actor timeout free of native children that would require a separate join.
    let setup = AssertUnwindSafe(Box::pin(claim_ddg_search(&mut service, false)))
        .catch_unwind()
        .await;
    let (turn, search, fetch, mut dispatch) = match setup {
        Ok(setup) => setup,
        Err(error) => finish_fixture(Err(error), cleanup_ddg_service(&mut service)),
    };
    let root = AuditRoot(temp_root("supervised-search-audit"));
    let path = root.0.join("audit.jsonl");
    let writer = AuditLog::new(AuditConfig {
        enabled: false,
        required: true,
        path: path.clone(),
        hash_chain: true,
    });
    let expected = writer.required_disabled_refusal().unwrap();
    service.set_audit_log(writer);
    let transport = Arc::new(PendingSearchResponse::default());
    dispatch.http_transport_for_tests = Some(transport.clone());

    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let reaped = AssertUnwindSafe(reap_ordinary_external_worker_for_tests(
            &handle, dispatch, None,
        ))
        .catch_unwind()
        .await;
        let shutdown = handle.shutdown().await;
        (reaped, shutdown)
    };
    let ((reaped, shutdown), mut exit) = tokio::time::timeout(Duration::from_secs(18), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .expect("supervised search and actor shutdown must finish");

    let checked = catch_unwind(AssertUnwindSafe(|| {
        match reaped {
            Ok(result) => result.expect("the provider driver must survive search refusal"),
            Err(payload) => resume_unwind(payload),
        }
        shutdown.unwrap();
        let service = &exit.service;
        let failures = service.completion_required_failures_for_tests(&turn.turn_id);
        let (stage, error) = failures.first().unwrap();
        assert_eq!(*stage, "external_audit_policy_refused");
        assert_eq!(
            (error.kind(), error.message()),
            (expected.kind(), expected.message())
        );
        let result = service.agent_turn_executions()[&turn.turn_id]
            .action_results
            .iter()
            .find(|result| result.action_id == search.id)
            .unwrap();
        assert_eq!(result.status, ActionStatus::Failed);
        assert_eq!(
            result.error.as_ref().unwrap().code,
            "network_search_unusable_response"
        );
        let label = format!("action result {}", search.id);
        let blocks: Vec<_> = service.agent_turn_contexts()[&turn.turn_id]
            .blocks()
            .iter()
            .filter(|block| block.source == ContextSourceKind::ActionResult && block.label == label)
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].content,
            mez_agent::action_result_context_content(result)
        );
        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
        assert_eq!(
            service.provider_ownership_for_tests(&turn.turn_id),
            (false, false)
        );
        assert!(!path.exists());
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
    }));
    finish_fixture(checked, cleanup_ddg_service(&mut exit.service));
}

struct AuditRoot(std::path::PathBuf);

impl Drop for AuditRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditFault {
    Disabled,
    AppendIo,
}

struct SiblingClaimProbe {
    turn: String,
    action: String,
    expected_error: Option<crate::MezError>,
}

async fn run_ddg_settlement_scenario(audit_fault: Option<AuditFault>) {
    let mut service = test_runtime_service();
    let primary = AssertUnwindSafe(Box::pin(ddg_settlement_scenario(&mut service, audit_fault)))
        .catch_unwind()
        .await;
    let (mut service, primary) = match primary {
        Ok(Some(probe)) => Box::pin(probe_budget_sibling_claim(service, probe)).await,
        Ok(None) => (service, Ok(())),
        Err(error) => (service, Err(error)),
    };
    finish_fixture(primary, cleanup_ddg_service(&mut service));
}

fn cleanup_ddg_service(service: &mut RuntimeSessionService) -> Vec<FixtureCleanupFailure> {
    settle_fixture(
        service,
        |service| service.terminate_all_pane_processes().map(|_| ()),
        |service| service.clear_agent_prompt_inputs(),
        |service| {
            let owner = service.pane_processes().retirement_owner();
            (owner.outstanding(), owner.has_cleanup_failure())
        },
    )
}

/// Exercise the worker-facing request with budget assembly enabled. This
/// claims only the still-unissued sibling; the completed search is not replayed.
async fn probe_budget_sibling_claim(
    mut service: RuntimeSessionService,
    probe: SiblingClaimProbe,
) -> (RuntimeSessionService, std::thread::Result<()>) {
    use crate::host::async_runtime::AsyncRuntimeSessionActor;
    use std::time::Duration;

    service.enable_runtime_budget_membership_for_tests();
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let claim = handle
            .claim_approved_external_action(probe.turn.clone(), probe.action.clone())
            .await;
        let shutdown = handle.shutdown().await;
        (claim, shutdown)
    };
    let ((claim, shutdown), exit) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(client, actor.run())
    })
    .await
    .expect("budget sibling claim and actor shutdown must finish");
    let checked = catch_unwind(AssertUnwindSafe(|| {
        shutdown.unwrap();
        match (claim, probe.expected_error) {
            (Ok(None), None) => {}
            (Err(error), Some(expected)) => assert_eq!(
                (error.kind(), error.message()),
                (expected.kind(), expected.message())
            ),
            _ => panic!("budget claim changed the retained audit disposition"),
        }
    }));
    (exit.service, checked)
}

/// Seeds an actual execution containing search and an independent fetch.
async fn queue_search_and_fetch(
    service: &mut RuntimeSessionService,
    start_pane_process: bool,
) -> (
    mez_agent::AgentTurnRecord,
    mez_agent::AgentAction,
    mez_agent::AgentAction,
) {
    service
        .attach_primary("primary", true, Size::new(100, 24).unwrap(), 120)
        .unwrap();
    if start_pane_process {
        service.start_initial_pane_process(Some("cat")).unwrap();
    }
    mark_test_pane_ready(service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .set_log_level("%1", AgentLogLevel::Debug)
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "research offline sources")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|row| row.turn_id == started.turn_id)
        .unwrap()
        .clone();
    service.remove_pending_agent_provider_task(&turn.turn_id);
    let search = mez_agent::AgentAction {
        id: "ddg-pending".into(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "offline fixture".into(),
            domains: vec![],
            recency_days: None,
            max_results: None,
        },
    };
    let fetch = mez_agent::AgentAction {
        id: "ddg-sibling".into(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/good".into(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect sources".into(),
                actions: vec![search.clone(), fetch.clone()],
            }),
            provider_transcript_events: vec![],
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: [&search, &fetch]
            .into_iter()
            .map(|action| {
                mez_agent::ActionResult::running(&turn, action, vec!["queued".into()], None)
            })
            .collect(),
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    (turn, search, fetch)
}

/// Claims only the first external action of the shared fixture.
async fn claim_ddg_search(
    service: &mut RuntimeSessionService,
    start_pane_process: bool,
) -> (
    mez_agent::AgentTurnRecord,
    mez_agent::AgentAction,
    mez_agent::AgentAction,
    crate::runtime::RuntimeApprovedExternalActionDispatch,
) {
    let (turn, search, fetch) = Box::pin(queue_search_and_fetch(service, start_pane_process)).await;
    let search_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &search.id)
        .unwrap()
        .unwrap();
    // One external action is issued at a time. The sibling remains queued,
    // not independently claimable until the search's terminal result settles.
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &fetch.id)
            .unwrap()
            .is_none()
    );
    (turn, search, fetch, search_dispatch)
}

const NAMED_SEARCH: &str = "[search]\ndefault_profile='work'\n[search.profiles.work]\nbackend='brave'\ncredential_ref='env:SYNTHETIC_BRAVE'\n";

/// Local refusal must not hold the external-action slot needed by the fetch.
#[tokio::test]
async fn unavailable_search_profile_settles_before_dispatch_and_leaves_fetch_claimable() {
    Box::pin(async {
        let mut service = test_runtime_service();
        service
            .replace_config_layers(vec![crate::config::ConfigLayer {
                name: "primary fixture".into(),
                path: None,
                format: crate::config::ConfigFormat::Toml,
                scope: crate::config::ConfigScope::Primary,
                trusted: true,
                text: NAMED_SEARCH.into(),
            }])
            .unwrap();
        assert_named_search_refused(&mut service).await;
    })
    .await;
}

/// A blank YAML live layer is inert, both when sourced and when reread from disk.
#[tokio::test]
async fn unavailable_search_profile_survives_blank_live_yaml() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

    Box::pin(async {
        for blank_on_reload in [false, true] {
            let root = AuditRoot(temp_root("search-blank-layer"));
            let live = root.0.join("live.yaml");
            let initial = if blank_on_reload { "{}\n" } else { " \n" };
            std::fs::write(&live, initial).unwrap();
            let mut service = test_runtime_service();
            service
                .replace_config_layers(vec![ConfigLayer {
                    name: "primary fixture".into(),
                    path: None,
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: NAMED_SEARCH.into(),
                }])
                .unwrap();
            let commands = mez_mux::command::parse_command_sequence(&format!(
                "source-file '{}'",
                live.display()
            ))
            .unwrap();
            crate::runtime::commands_support::runtime_source_file_command(
                &mut service,
                &commands[0],
            )
            .unwrap();
            if blank_on_reload {
                std::fs::write(&live, " \n").unwrap();
                service.reload_config_layers_from_disk().unwrap();
            }
            assert_named_search_refused(&mut service).await;
        }
    })
    .await;
}

/// A failed read of a later layer cannot publish the new primary text ahead of
/// the registry, or the successful retry would see no search change to apply.
#[tokio::test]
async fn unavailable_search_profile_applies_after_failed_reload_retry() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

    Box::pin(async {
        let root = AuditRoot(temp_root("search-reload-retry"));
        let primary = root.0.join("config.toml");
        let live = root.0.join("live.toml");
        std::fs::write(&primary, "").unwrap();
        std::fs::write(&live, "").unwrap();
        let mut service = test_runtime_service();
        service
            .replace_config_layers(vec![
                ConfigLayer {
                    name: "primary fixture".into(),
                    path: Some(primary.clone()),
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: String::new(),
                },
                ConfigLayer {
                    name: "live fixture".into(),
                    path: Some(live.clone()),
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::LiveOverride,
                    trusted: true,
                    text: String::new(),
                },
            ])
            .unwrap();
        std::fs::write(&primary, NAMED_SEARCH).unwrap();
        std::fs::remove_file(&live).unwrap();
        assert!(service.reload_config_layers_from_disk().is_err());
        std::fs::write(&live, "").unwrap();
        service.reload_config_layers_from_disk().unwrap();
        assert_named_search_refused(&mut service).await;
    })
    .await;
}

async fn assert_named_search_refused(service: &mut RuntimeSessionService) {
    let (turn, search, fetch) = Box::pin(queue_search_and_fetch(service, false)).await;
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &search.id)
            .unwrap()
            .is_none()
    );
    let result = &service.agent_turn_executions()[&turn.turn_id].action_results[0];
    assert_eq!(result.status, ActionStatus::Failed);
    assert_eq!(
        result.error.as_ref().unwrap().code,
        "search_profile_unavailable"
    );
    assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &search.id));
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &search.id)
            .unwrap()
            .is_none()
    );
    let sibling = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("fetch must remain claimable");
    assert_eq!(sibling.action.id, fetch.id);
}

/// Exercises only real producer/claim/progress/completion interfaces.
async fn ddg_settlement_scenario(
    service: &mut RuntimeSessionService,
    audit_fault: Option<AuditFault>,
) -> Option<SiblingClaimProbe> {
    let (turn, search, fetch, search_dispatch) = Box::pin(claim_ddg_search(service, true)).await;
    let mut sources = vec![];
    let transport = PendingSearchResponse::default();
    let failed = crate::integrations::agent::network::execute_network_action_with_transport_async_with_progress(
        &turn, &search, &transport, &mut |source| sources.push(source),
    ).await.unwrap();
    assert_eq!(failed.status, ActionStatus::Failed);
    assert_eq!(
        failed.error.as_ref().unwrap().code,
        "network_search_unusable_response"
    );
    assert_eq!(sources.len(), 1);
    assert_eq!(transport.0.load(Ordering::SeqCst), 1);
    if let Some(audit_fault) = audit_fault {
        use crate::security::audit::{AuditConfig, AuditLog};

        let root = AuditRoot(temp_root("search-completion-audit"));
        let path = root.0.join("search-completion-audit.jsonl");
        let append_io = audit_fault == AuditFault::AppendIo;
        if append_io {
            // The synchronous append actually attempts to open this directory.
            std::fs::create_dir(&path).unwrap();
        }
        let writer = AuditLog::new(AuditConfig {
            enabled: append_io,
            required: true,
            path: path.clone(),
            hash_chain: true,
        });
        let policy_refusal = writer.required_disabled_refusal();
        service.set_audit_log(writer);
        let outcome = || crate::runtime::RuntimeApprovedExternalActionOutcome {
            turn_id: turn.turn_id.clone(),
            action_id: search.id.clone(),
            attempt: search_dispatch.attempt.clone(),
            result: Ok(failed.clone()),
            mcp_transport: None,
        };
        let result = service.complete_external_action_with_retained_refusal(outcome());
        let (expected_stage, expected) = if let Some(expected) = policy_refusal {
            let (applied, refusal) = result.unwrap();
            assert!(!applied);
            let refusal = refusal.expect("the original issued search must own the refusal");
            assert_eq!(
                (refusal.kind(), refusal.message()),
                (expected.kind(), expected.message())
            );
            ("external_audit_policy_refused", expected)
        } else {
            let error = result.expect_err("an entered append failure must not become local");
            assert_eq!(error.kind(), crate::MezErrorKind::Io);
            ("external_audit_entered", error)
        };
        let failures = service.completion_required_failures_for_tests(&turn.turn_id);
        let (stage, cause) = failures.first().unwrap();
        assert_eq!(*stage, expected_stage);
        assert_eq!(
            (cause.kind(), cause.message()),
            (expected.kind(), expected.message())
        );
        assert!(
            service.agent_turn_executions()[&turn.turn_id]
                .action_results
                .contains(&failed)
        );
        let label = format!("action result {}", search.id);
        let count_result = |service: &RuntimeSessionService| {
            service.agent_turn_contexts()[&turn.turn_id]
                .blocks()
                .iter()
                .filter(|block| {
                    block.source == ContextSourceKind::ActionResult
                        && block.label == label
                        && block.content == mez_agent::action_result_context_content(&failed)
                })
                .count()
        };
        assert_eq!(count_result(service), 1);
        match service.complete_external_action_with_retained_refusal(outcome()) {
            Ok((false, None)) => {}
            Err(error) => assert_eq!(
                (error.kind(), error.message()),
                (expected.kind(), expected.message())
            ),
            other => panic!("duplicate search acquired fresh authority: {other:?}"),
        }
        assert_eq!(count_result(service), 1);
        assert_eq!(
            service.provider_ownership_for_tests(&turn.turn_id),
            (false, false)
        );
        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
        assert!(
            !service
                .pending_approved_external_actions()
                .contains(&(turn.turn_id.clone(), fetch.id.clone()))
        );
        let claim = service.claim_approved_external_action(&turn.turn_id, &fetch.id);
        if append_io {
            let Err(error) = claim else {
                panic!("sibling claim masked the original append error");
            };
            assert_eq!(
                (error.kind(), error.message()),
                (expected.kind(), expected.message())
            );
        } else {
            assert!(claim.unwrap().is_none());
        }
        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
        let retained = service.completion_required_failures_for_tests(&turn.turn_id);
        let signature = |errors: &[(&'static str, crate::MezError)]| -> Vec<_> {
            errors
                .iter()
                .map(|(stage, cause)| (*stage, cause.kind(), cause.message().to_owned()))
                .collect()
        };
        assert_eq!(signature(&failures), signature(&retained));
        if append_io {
            assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
        } else {
            assert!(!path.exists());
        }
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
        return Some(SiblingClaimProbe {
            turn: turn.turn_id,
            action: fetch.id,
            expected_error: append_io.then_some(expected),
        });
    }
    let mut progress = crate::runtime::RuntimeApprovedExternalActionProgress {
        presentation: mez_agent::ActionPresentationProgress::new(
            turn.turn_id.clone(),
            search.id.clone(),
            mez_agent::ActionPresentationExecutionIdentity::Attempt(
                search_dispatch.attempt.clone(),
            ),
            1,
            mez_agent::ActionPresentationComponentIdentity::ProvisionalReadBody,
            sources.remove(0),
        ),
    };
    let mut wrong_attempt = progress.clone();
    wrong_attempt.presentation.execution = mez_agent::ActionPresentationExecutionIdentity::Attempt(
        format!("{}-stale", search_dispatch.attempt),
    );
    assert!(
        !service
            .apply_approved_external_action_progress(wrong_attempt)
            .unwrap()
    );
    assert!(
        service
            .apply_approved_external_action_progress(progress.clone())
            .unwrap()
    );
    assert!(
        !service
            .apply_approved_external_action_progress(progress.clone())
            .unwrap()
    );
    let before = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(before.contains("PROVISIONAL_DDG_HIT"), "{before}");
    let replay = failed.clone();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id.clone(),
                    attempt: search_dispatch.attempt.clone(),
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let after = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!after.contains("PROVISIONAL_DDG_HIT"), "{after}");
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
    progress.presentation.revision = 2;
    assert!(
        !service
            .apply_approved_external_action_progress(progress)
            .unwrap()
    );
    let fetch_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("queued sibling remains owned after search failure");
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: fetch.id.clone(),
                    attempt: fetch_dispatch.attempt,
                    result: Ok(mez_agent::ActionResult::succeeded(
                        &turn,
                        &fetch,
                        vec!["USABLE_SIBLING_BODY".into()],
                        None
                    )),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(service.agent_provider_task_is_pending(&turn.turn_id));
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    for marker in ["network_search_unusable_response", "USABLE_SIBLING_BODY"] {
        assert_eq!(
            context
                .blocks()
                .iter()
                .filter(|block| block.source == ContextSourceKind::ActionResult
                    && block.content.contains(marker))
                .count(),
            1,
            "{marker}"
        );
    }
    assert!(
        context
            .blocks()
            .iter()
            .all(|block| !block.content.contains("PROVISIONAL_DDG_HIT")
                && !block.content.contains("No web results were found."))
    );
    assert!(
        !service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id,
                    attempt: search_dispatch.attempt,
                    result: Ok(replay),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    for marker in ["network_search_unusable_response", "USABLE_SIBLING_BODY"] {
        assert_eq!(
            context
                .blocks()
                .iter()
                .filter(|block| block.source == ContextSourceKind::ActionResult
                    && block.content.contains(marker))
                .count(),
            1
        );
    }
    None
}

/// Retains actual secondary evidence without exposing arbitrary error/panic
/// text. No reported PID, fresh lease, or replacement cleanup owner is created.
enum FixtureCleanupFailure {
    Native(crate::MezError),
    Panic(&'static str, Box<dyn Any + Send>),
    UnprovenNative { outstanding: usize, failed: bool },
}

impl std::fmt::Debug for FixtureCleanupFailure {
    /// Prints closed stage/count facts only, never retained payload contents.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(_) => formatter.write_str("NativeError"),
            Self::Panic(stage, _) => formatter.debug_tuple("Panic").field(stage).finish(),
            Self::UnprovenNative {
                outstanding,
                failed,
            } => formatter
                .debug_struct("UnprovenNative")
                .field("outstanding", outstanding)
                .field("failed", failed)
                .finish(),
        }
    }
}

/// Owns the unchanged primary panic together with every secondary cleanup
/// failure; a later failure cannot overwrite an earlier native outcome.
struct FixtureFailure {
    primary: Option<Box<dyn Any + Send>>,
    cleanup: Vec<FixtureCleanupFailure>,
}

/// Attempts both existing cleanup owners exactly once, independently of panic
/// or error, then checks the original retirement owner without native probing.
fn settle_fixture<S>(
    state: &mut S,
    native: impl FnOnce(&mut S) -> crate::Result<()>,
    selectors: impl FnOnce(&mut S),
    owner: impl FnOnce(&S) -> (usize, bool),
) -> Vec<FixtureCleanupFailure> {
    let mut failures = Vec::new();
    match catch_unwind(AssertUnwindSafe(|| native(state))) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => failures.push(FixtureCleanupFailure::Native(error)),
        Err(payload) => failures.push(FixtureCleanupFailure::Panic("native", payload)),
    }
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| selectors(state))) {
        failures.push(FixtureCleanupFailure::Panic("selectors", payload));
    }
    match catch_unwind(AssertUnwindSafe(|| owner(state))) {
        Ok((0, false)) => {}
        Ok((outstanding, failed)) => {
            failures.push(FixtureCleanupFailure::UnprovenNative {
                outstanding,
                failed,
            });
        }
        Err(payload) => failures.push(FixtureCleanupFailure::Panic("owner", payload)),
    }
    failures
}

/// Resumes the identical primary on successful cleanup. Compound failure owns
/// both primary and secondary payloads instead of fabricating a healthy exit.
fn finish_fixture<T>(primary: std::thread::Result<T>, cleanup: Vec<FixtureCleanupFailure>) -> T {
    if cleanup.is_empty() {
        return primary.unwrap_or_else(|payload| resume_unwind(payload));
    }
    eprintln!(
        "DDG fixture cleanup: primary_failed={} secondary={cleanup:?}",
        primary.is_err()
    );
    resume_unwind(Box::new(FixtureFailure {
        primary: primary.err(),
        cleanup,
    }));
}

/// Process-free success and primary-panic controls protect cleanup ordering and
/// identical primary payload custody without spawning a shell or provider.
#[test]
fn ddg_fixture_cleanup_success_preserves_primary_and_runs_both_owners() {
    let mut stages = Vec::new();
    let cleanup = settle_fixture(
        &mut stages,
        |stages| {
            stages.push("native");
            Ok(())
        },
        |stages| stages.push("selectors"),
        |stages| {
            assert_eq!(stages, &["native", "selectors"]);
            (0, false)
        },
    );
    assert!(cleanup.is_empty());
    assert_eq!(finish_fixture(Ok(7), cleanup), 7);
    let original = Box::new(42_u32) as Box<dyn Any + Send>;
    let primary = catch_unwind(AssertUnwindSafe(|| {
        finish_fixture::<()>(Err(original), vec![])
    }))
    .unwrap_err();
    assert_eq!(*primary.downcast::<u32>().unwrap(), 42);
}

/// Process-free injected panics prove selector cleanup and owner inspection
/// still run after native failure, with every primary/secondary payload held.
#[test]
fn ddg_fixture_cleanup_compound_failure_retains_original_evidence() {
    let mut stages = Vec::new();
    let cleanup = settle_fixture(
        &mut stages,
        |stages| {
            stages.push("native");
            std::panic::panic_any(11_u32)
        },
        |stages| {
            stages.push("selectors");
            std::panic::panic_any(12_u32)
        },
        |stages| {
            assert_eq!(stages, &["native", "selectors"]);
            (1, true)
        },
    );
    let failure = catch_unwind(AssertUnwindSafe(|| {
        finish_fixture::<()>(Err(Box::new(10_u32)), cleanup);
    }))
    .unwrap_err()
    .downcast::<FixtureFailure>()
    .unwrap();
    assert_eq!(*failure.primary.unwrap().downcast::<u32>().unwrap(), 10);
    let mut cleanup = failure.cleanup.into_iter();
    let Some(FixtureCleanupFailure::Panic("native", native)) = cleanup.next() else {
        panic!("native evidence missing")
    };
    assert_eq!(*native.downcast::<u32>().unwrap(), 11);
    let Some(FixtureCleanupFailure::Panic("selectors", selectors)) = cleanup.next() else {
        panic!("selector evidence missing")
    };
    assert_eq!(*selectors.downcast::<u32>().unwrap(), 12);
    assert!(matches!(
        cleanup.next(),
        Some(FixtureCleanupFailure::UnprovenNative {
            outstanding: 1,
            failed: true
        })
    ));
    assert!(cleanup.next().is_none());
}

/// A returned native error remains a failure even when the original owner's
/// counts are zero. Selector cleanup still runs, and safe diagnostics cannot
/// leak the retained error's synthetic private-message canary.
#[test]
fn ddg_fixture_cleanup_native_error_is_not_erased_by_zero_owner_counts() {
    let mut selectors_ran = false;
    let cleanup = settle_fixture(
        &mut selectors_ran,
        |_| Err(crate::MezError::invalid_state("PRIVATE_CLEANUP_CANARY")),
        |ran| *ran = true,
        |_| (0, false),
    );
    assert!(selectors_ran);
    assert_eq!(format!("{cleanup:?}"), "[NativeError]");
    let failure = catch_unwind(AssertUnwindSafe(|| finish_fixture(Ok(()), cleanup)))
        .unwrap_err()
        .downcast::<FixtureFailure>()
        .unwrap();
    assert!(failure.primary.is_none());
    let mut cleanup = failure.cleanup.into_iter();
    let Some(FixtureCleanupFailure::Native(error)) = cleanup.next() else {
        panic!("native error evidence missing")
    };
    assert_eq!(error.to_string(), "InvalidState: PRIVATE_CLEANUP_CANARY");
    assert!(cleanup.next().is_none());
}
