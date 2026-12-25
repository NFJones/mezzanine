//! Actual HTTP response -> durable terminal receipt -> original monitor hold.
//! Adoption controls also execute the original harmless native candidate once.

use super::*;
use crate::host::async_runtime::AsyncRuntimeSessionActor;
use crate::integrations::http::ReqwestProviderHttpTransport;
use futures_util::FutureExt;
use mez_agent::token_budget::TokenLimit;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn budget_completed_response_equality_holds_original_until_sufficient_raise() {
    Box::pin(qualify(CompletionCase::Release)).await;
}

#[tokio::test]
async fn budget_completed_response_reports_late_draining_once() {
    Box::pin(qualify(CompletionCase::LateDraining)).await;
}

#[tokio::test]
async fn budget_completed_response_stop_cannot_publish_after_policy_raise() {
    Box::pin(qualify(CompletionCase::Stop)).await;
}

#[tokio::test]
async fn budget_completed_response_read_refusal_retains_original_until_recovery() {
    Box::pin(qualify(CompletionCase::ReadFailure)).await;
}

#[tokio::test]
async fn budget_completed_response_adopts_and_executes_original_native_candidate_once() {
    Box::pin(qualify(CompletionCase::Adopt)).await;
}

#[tokio::test]
async fn budget_completed_response_lift_does_not_authorize_pane_transfer() {
    Box::pin(qualify(CompletionCase::PaneContainment)).await;
}

/// A ready pane can get its own resolver grant, not a payload grant.
#[tokio::test]
async fn budget_completed_response_pane_resolver_claims_only_generated_input() {
    Box::pin(qualify(CompletionCase::PaneResolution)).await;
}

/// An unresolved pre-shell gate cannot be treated as permission to inspect paths.
#[tokio::test]
async fn budget_completed_response_pane_resolver_waits_for_blocking_hook() {
    Box::pin(qualify(CompletionCase::PaneResolutionHook)).await;
}

/// Complete path evidence permits an independent capability claim, not the workload.
#[tokio::test]
async fn budget_completed_response_pane_capability_claims_only_generated_input() {
    Box::pin(qualify(CompletionCase::PaneCapability)).await;
}

#[tokio::test]
async fn budget_completed_response_approved_pane_action_can_claim_readiness_only() {
    Box::pin(qualify(CompletionCase::PaneApproval)).await;
}

/// An exact human approval does not replace the final budget writer grant.
#[tokio::test]
async fn budget_completed_response_approved_ready_pane_issues_once_after_lift() {
    Box::pin(qualify(CompletionCase::PaneApprovalReady)).await;
}

/// A dependent pane approval must not strand its search prerequisite. A
/// failed search must not retire the original, still-authorizable pane writer.
#[tokio::test]
async fn budget_completed_response_failed_search_preserves_dependent_pane_writer() {
    Box::pin(qualify(CompletionCase::SearchWithPaneApproval)).await;
}

/// A successful search releases the parked issue query, not the pane writer.
#[tokio::test]
async fn budget_completed_response_successful_search_releases_dependent_issue_query() {
    Box::pin(qualify(CompletionCase::SuccessfulSearchWithPaneApproval)).await;
}

/// No delegation starts while a sibling requires the dependent pane writer.
#[tokio::test]
async fn budget_completed_response_search_spawn_conflict_preserves_pane_approval() {
    Box::pin(qualify(CompletionCase::SearchSpawnConflictWithPaneApproval)).await;
}

#[tokio::test]
async fn budget_completed_response_failed_search_settles_unissued_spawn() {
    Box::pin(qualify(
        CompletionCase::FailedSearchWithSpawnAndPaneApproval,
    ))
    .await;
}

#[tokio::test]
async fn budget_completed_response_search_shell_conflict_preserves_pane_approval() {
    Box::pin(qualify(CompletionCase::SearchShellConflictWithPaneApproval)).await;
}

#[tokio::test]
async fn budget_completed_response_search_pane_denial_settles_without_capacity() {
    Box::pin(qualify(CompletionCase::SearchWithPaneDenial)).await;
}

#[tokio::test]
async fn budget_completed_response_search_pane_denial_preserves_failed_search() {
    Box::pin(qualify(CompletionCase::FailedSearchWithPaneDenial)).await;
}

#[tokio::test]
async fn budget_completed_response_search_pane_denial_retains_applied_audit_failure() {
    Box::pin(qualify(CompletionCase::SearchPaneDenialAuditRefusal)).await;
}

#[tokio::test]
async fn budget_completed_response_search_pane_denial_retains_physical_audit_failure() {
    Box::pin(qualify(
        CompletionCase::SearchPaneDenialPhysicalAuditFailure,
    ))
    .await;
}

#[tokio::test]
async fn budget_completed_response_search_pane_denial_retains_project_write_failure() {
    Box::pin(qualify(CompletionCase::SearchPaneDenialProjectWriteFailure)).await;
}

/// A failed memory worker cannot strand a later unstarted issue query.
#[tokio::test]
async fn budget_completed_response_search_local_failure_preserves_pane_approval() {
    Box::pin(qualify(CompletionCase::SearchLocalFailureWithPaneApproval)).await;
}

/// A locally refused search still publishes its result before pane redirect.
#[tokio::test]
async fn budget_completed_response_unavailable_search_then_pane_redirect_corrects() {
    Box::pin(qualify(CompletionCase::UnavailableSearchWithPaneRedirect)).await;
}

/// Disconnecting the original decider must revoke an unissued workload.
#[tokio::test]
async fn budget_completed_response_approved_ready_pane_refuses_detached_decider() {
    Box::pin(qualify(CompletionCase::PaneApprovalDetached)).await;
}

/// Changing mode does not authorize the approved command on another transport.
#[tokio::test]
async fn budget_completed_response_approved_ready_pane_refuses_native_redispatch() {
    Box::pin(qualify(CompletionCase::PaneApprovalModeChanged)).await;
}

/// An unsupported staged pane patch must not consume a pending human decision.
#[tokio::test]
async fn budget_completed_response_pane_patch_approval_stays_pending() {
    Box::pin(qualify(CompletionCase::PanePatchApproval)).await;
}

async fn assert_pane_patch_approval_stays_pending(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    instance: &crate::runtime::PaneProcessInstance,
    turn: &str,
) {
    let pending = pane_approval_control(
        handle,
        primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    let [request] = pending["result"]["approvals"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("expected one pending pane patch approval: {pending}");
    };
    assert_eq!(request["action_kind"], "apply_patch");
    for (key, change_mode) in [("patch-in-pane", false), ("patch-after-mode-change", true)] {
        if change_mode {
            let mode = Box::pin(
                handle.execute_agent_shell_command(primary.clone(), "/shell-mode native".into()),
            )
            .await
            .unwrap();
            assert!(mode.contains("effective=native"), "{mode}");
        }
        let decision = pane_approval_control(
            handle,
            primary,
            "approval/decide",
            serde_json::json!({
                "approval_id":request["id"], "decision":"approve", "idempotency_key":key
            }),
        )
        .await;
        assert!(
            decision["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("pane patch approval is unavailable")),
            "{decision}"
        );
        let after = pane_approval_control(
            handle,
            primary,
            "approval/list",
            serde_json::json!({"state":"pending"}),
        )
        .await;
        assert_eq!(after["result"]["approvals"], pending["result"]["approvals"]);
        assert!(
            handle
                .drain_pane_process_io_side_effects(instance.clone(), 64)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !handle
                .drain_runtime_side_effects(256)
                .await
                .unwrap()
                .iter()
                .any(|effect| match effect {
                    RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } => turn_id == turn,
                    RuntimeSideEffect::DispatchNativeFilesystemAction { .. } => true,
                    _ => false,
                })
        );
    }
}

async fn assert_pane_approval_refuses_native_redispatch(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    instance: &crate::runtime::PaneProcessInstance,
    turn: &str,
) {
    let mode =
        Box::pin(handle.execute_agent_shell_command(primary.clone(), "/shell-mode native".into()))
            .await
            .unwrap();
    assert!(mode.contains("effective=native"), "{mode}");
    Box::pin(handle.refresh_completion_budget_activity(turn))
        .await
        .unwrap();
    assert!(
        handle
            .budget_capability_lift_evidence_for_tests(turn)
            .await
            .unwrap()
            .0
    );
    for _ in 0..2 {
        assert!(
            !handle
                .redispatch_stored_shell_for_tests(turn)
                .await
                .unwrap(),
            "stored redispatch created native work for a pane approval"
        );
        Box::pin(handle.refresh_held_provider_budget_activity())
            .await
            .unwrap();
    }
    assert!(
        !handle
            .drain_runtime_side_effects(256)
            .await
            .unwrap()
            .iter()
            .any(|effect| matches!(effect,
                RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == turn
            )),
        "pane approval offered a native effect after a mode change"
    );
    assert!(
        handle
            .drain_pane_process_io_side_effects(instance.clone(), 64)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        handle
            .pane_certification_snapshot("%1")
            .await
            .unwrap()
            .running_shell_transactions,
        0
    );
    assert!(handle.agent_turn_is_running(turn).await.unwrap());
}

/// Hold the writer result across a same-ID command substitution, then let
/// maintenance select the unchanged approval again. No PTY input is delivered.
async fn assert_approved_ready_pane_transfer(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    instance: &crate::runtime::PaneProcessInstance,
    turn: &str,
) -> String {
    handle
        .finish_changed_budget_readiness_action_for_tests(turn)
        .await
        .unwrap();
    assert!(
        handle
            .drain_pane_process_io_side_effects(instance.clone(), 64)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !handle
            .drain_timer_side_effects(64)
            .await
            .unwrap()
            .iter()
            .any(|effect| matches!(effect,
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == crate::runtime::RuntimeTimerKind::BudgetPaneWorkload
            ))
    );
    for _ in 0..2 {
        handle
            .refresh_held_provider_budget_activity()
            .await
            .unwrap();
    }
    let input = handle
        .drain_pane_process_io_side_effects(instance.clone(), 64)
        .await
        .unwrap();
    let [
        RuntimeSideEffect::PaneProcessIo {
            instance: target,
            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
        },
    ] = input.as_slice()
    else {
        panic!("expected one original approved workload offer");
    };
    assert_eq!(target, instance);
    let marker = delivery.write_failure_marker().unwrap();
    let timers = handle.drain_timer_side_effects(64).await.unwrap();
    assert_eq!(
        timers
            .iter()
            .filter(|effect| matches!(effect,
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == crate::runtime::RuntimeTimerKind::BudgetPaneWorkload
                        && key.owner_id == marker
            ))
            .count(),
        1
    );
    marker.to_owned()
}

/// Return the exact issued callback without delivering wrapper bytes to the PTY.
async fn assert_mixed_pane_correction(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    instance: &crate::runtime::PaneProcessInstance,
    agent: AgentId,
    turn: &str,
    marker: String,
    mode: CompletionCase,
) {
    let mut failed = RuntimeEventBatch::new();
    failed.push(RuntimeEvent::PaneProcess {
        instance: instance.clone(),
        event: crate::runtime::PaneProcessEvent::ShellTransactionWriteFailed {
            marker,
            error: "offline mixed pane write failure".into(),
        },
    });
    assert_eq!(
        handle
            .submit_runtime_events(failed.clone())
            .await
            .unwrap()
            .applied,
        1
    );
    assert_eq!(
        handle.submit_runtime_events(failed).await.unwrap().applied,
        0
    );
    if mode == CompletionCase::SearchLocalFailureWithPaneApproval {
        // Disabled memory is not model-correctable even alongside a pane error.
        settle_external_fixture_bookkeeping(handle).await.unwrap();
        assert!(!handle.agent_turn_is_running(turn).await.unwrap());
        assert!(
            handle
                .claim_configured_agent_provider_task(agent, turn.to_owned())
                .await
                .unwrap()
                .is_none()
        );
    } else {
        assert_mixed_correction_results(handle, agent, turn, mode).await;
    }
}

async fn assert_mixed_correction_results(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    agent: AgentId,
    turn: &str,
    mode: CompletionCase,
) {
    settle_external_fixture_bookkeeping(handle).await.unwrap();
    let correction = handle
        .claim_configured_agent_provider_task(agent, turn.to_owned())
        .await
        .unwrap()
        .expect("all original slots must reach same-turn correction");
    assert_eq!(correction.turn.turn_id, turn);
    let context = correction.context.durable();
    let mut ids = std::collections::BTreeSet::new();
    let mut slots = Vec::new();
    for block in context
        .blocks()
        .iter()
        .filter(|block| block.source == mez_agent::ContextSourceKind::ActionResult)
    {
        let mut lines = block.content.lines();
        let header = lines.next().unwrap();
        let fields = header
            .strip_prefix("[action_result ")
            .unwrap()
            .strip_suffix(']')
            .unwrap();
        let fields = fields.split_whitespace().collect::<Vec<_>>();
        let [id, kind, status] = fields.as_slice() else {
            panic!("invalid result header: {header}")
        };
        assert!(ids.insert(*id), "duplicate result for slot {id}");
        assert_eq!(block.label, format!("action result {id}"));
        slots.push((
            *kind,
            *status,
            lines.find(|line| line.starts_with("error: ")),
        ));
    }
    let absent = mode == CompletionCase::UnavailableSearchWithPaneRedirect;
    let failed_spawn = mode == CompletionCase::FailedSearchWithSpawnAndPaneApproval;
    let failed_search = absent || failed_spawn || mode == CompletionCase::SearchWithPaneApproval;
    let spawn = failed_spawn || mode == CompletionCase::SearchSpawnConflictWithPaneApproval;
    let shell = mode == CompletionCase::SearchShellConflictWithPaneApproval;
    let mut expected = vec![(
        "web_search",
        if failed_search { "failed" } else { "succeeded" },
    )];
    if failed_spawn {
        expected.push(("spawn_agent", "cancelled"));
        assert!(slots.contains(&("spawn_agent", "cancelled", Some("error: action_abandoned_not_started action was not started because another action in the same batch failed"))));
    } else if spawn {
        expected.push(("spawn_agent", "failed"));
        assert!(slots.contains(&("spawn_agent", "failed", Some("error: invalid_params submit spawn_agent separately from a search batch awaiting pane approval"))));
    } else if !shell {
        expected.push((
            "issue_query",
            if failed_search {
                "cancelled"
            } else {
                "succeeded"
            },
        ));
    }
    if shell {
        expected.push(("shell_command", "failed"));
        assert!(slots.contains(&("shell_command", "failed", Some("error: search_pane_sibling_not_started submit shell work separately from a search batch awaiting a dependent pane approval"))));
    }
    // Redirect settles the approval successfully without transferring a writer.
    expected.push(("shell_command", if absent { "succeeded" } else { "failed" }));
    let mut actual = slots
        .iter()
        .map(|&(kind, status, _)| (kind, status))
        .collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "original settlement: {slots:?}");
    let witness = if absent {
        "search_profile_unavailable"
    } else {
        "offline mixed pane write failure"
    };
    assert!(
        slots
            .iter()
            .any(|(_, _, error)| error.is_some_and(|error| error.contains(witness))),
        "missing {witness}: {slots:?}"
    );
}

#[tokio::test]
async fn budget_completed_response_pane_approval_rejects_replaced_proposal() {
    Box::pin(qualify(CompletionCase::PaneApprovalReplacement)).await;
}

/// A new foreground CWD cannot rebind an otherwise unchanged pending command.
#[tokio::test]
async fn budget_completed_response_approved_pane_rejects_changed_directory() {
    Box::pin(qualify(CompletionCase::PaneApprovalDirectoryChanged)).await;
}

/// Neither once decision is consumed when the ordered writer cannot advance
/// past another unfinished approval in the same response.
#[tokio::test]
async fn budget_completed_response_approved_pane_rejects_competing_slots() {
    Box::pin(qualify(CompletionCase::PaneApprovalSiblings)).await;
}

async fn pane_approval_control(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({"jsonrpc":"2.0", "id":method, "method":method, "params":params})
        .to_string();
    let outcome = Box::pin(handle.handle_control_input_for_connection(
        crate::control::encode_control_body(&body),
        4096,
        crate::control::ControlConnectionState::trusted_existing_client(primary.clone()),
    ))
    .await
    .unwrap();
    let (reply, _) = crate::control::decode_control_frame(&outcome.output, 4096).unwrap();
    serde_json::from_str(&reply).unwrap()
}

/// A cold pane has no frozen ready context; normal policy reconciliation may
/// resolve its prompt, but the owning test still requires no payload transfer.
async fn resolve_cold_pane_approval_by_policy(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
) {
    let reply = pane_approval_control(
        handle,
        primary,
        "agent/shell/command",
        serde_json::json!({"input":"/approval full-access", "idempotency_key":"cold-pane-policy"}),
    )
    .await;
    assert!(reply.get("result").is_some(), "{reply}");
    let pending = pane_approval_control(
        handle,
        primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    assert_eq!(pending["result"]["approvals"], serde_json::json!([]));
}

/// Drives approval refusals independently of the large provider fixture future.
async fn assert_pane_approval_refusal(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    instance: &crate::runtime::PaneProcessInstance,
    turn: &str,
    directory_change: Option<(&std::path::Path, u32)>,
    writer: TokenUsageStore,
    operation: crate::storage::token_usage::budget::operations::BudgetPolicyOperation,
) {
    let list = || {
        pane_approval_control(
            handle,
            primary,
            "approval/list",
            serde_json::json!({"state":"pending"}),
        )
    };
    let pending = list().await;
    let requests = pending["result"]["approvals"].as_array().unwrap();
    assert_eq!(
        requests.len(),
        if directory_change.is_some() { 1 } else { 2 }
    );
    let reason = if let Some((directory, process_group_id)) = directory_change {
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: crate::runtime::PaneProcessEvent::Pane(
                crate::runtime::PaneEvent::ForegroundProcess {
                    pane_id: instance.pane_id.clone(),
                    process_name: "sh".into(),
                    process_group_id,
                    current_working_directory: Some(directory.to_str().unwrap().into()),
                },
            ),
        });
        // The reducer records the CWD even when the pane title is unchanged.
        assert_eq!(
            handle.submit_runtime_events(events).await.unwrap().accepted,
            1
        );
        assert_eq!(
            handle
                .pane_certification_snapshot("%1")
                .await
                .unwrap()
                .readiness,
            mez_agent::PaneReadinessState::Ready
        );
        "original proposal or mode"
    } else {
        "unfinished sibling actions"
    };
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["action_kind"], "shell_command");
        let reply = pane_approval_control(
            handle,
            primary,
            "approval/decide",
            serde_json::json!({
                "approval_id":request["id"], "decision":"approve", "scope":{"persistence":"once"},
                "idempotency_key":format!("refused-pane-approval-{index}"),
            }),
        )
        .await;
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(reason)),
            "{reply}"
        );
    }
    assert_eq!(
        list().await["result"]["approvals"],
        pending["result"]["approvals"]
    );
    if directory_change.is_some() {
        for (method, params) in [
            (
                "config/set",
                serde_json::json!({"path":"permissions.approval_policy", "value":"full-access",
                    "persist":{"scope":"live"}, "idempotency_key":"frozen-pane-global-policy"}),
            ),
            (
                "agent/shell/command",
                serde_json::json!({"input":"/approval host-access", "idempotency_key":"frozen-pane-local-policy"}),
            ),
        ] {
            let reply = pane_approval_control(handle, primary, method, params).await;
            assert!(reply.get("result").is_some(), "{method}: {reply}");
            assert_eq!(
                list().await["result"]["approvals"],
                pending["result"]["approvals"],
                "{method} consumed a frozen pane proposal"
            );
        }
    }
    tokio::task::spawn_blocking(move || writer.commit_budget_policy(&operation))
        .await
        .unwrap()
        .unwrap();
    Box::pin(handle.refresh_completion_budget_activity(turn))
        .await
        .unwrap();
    for _ in 0..2 {
        Box::pin(handle.refresh_held_provider_budget_activity())
            .await
            .unwrap();
    }
    assert!(
        handle
            .drain_pane_process_io_side_effects(instance.clone(), 64)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !handle
            .drain_timer_side_effects(64)
            .await
            .unwrap()
            .iter()
            .any(|effect| matches!(effect,
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == crate::runtime::RuntimeTimerKind::BudgetPaneWorkload
            ))
    );
    assert_eq!(
        handle
            .pane_certification_snapshot("%1")
            .await
            .unwrap()
            .running_shell_transactions,
        0
    );
}

/// The provider preparation RPC may claim one exact readiness probe, not
/// inference or a path resolver. The held adapter observes actor enqueue only.
#[tokio::test]
async fn runtime_budget_provider_readiness_writer_orders_exact_probe() {
    for (exhausted, supervised) in [(false, false), (true, false), (true, true)] {
        let (mut service, agent, turn) =
            super::super::incomplete::prepared_fixture("qualify a readiness probe").await;
        let path = service
            .agent_transcript_store()
            .unwrap()
            .root()
            .parent()
            .unwrap()
            .to_owned();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut root = super::super::budget_custody::FixtureRoot(Some(path.clone()));
        let store = TokenUsageStore::new(path.join("usage.sqlite"));
        let mut layers = service.config_layers().to_vec();
        layers[0].text = layers[0]
            .text
            .replace("shell_mode=\"native\"", "shell_mode=\"pane\"")
            .replace(
                "sandbox=\"policy-only\"",
                "sandbox=\"policy-only\"\nread_scopes=[\".\"]",
            );
        service.replace_config_layers_async(layers).await.unwrap();
        service.clear_agent_shell_mode_override("%1");
        let mut trust = crate::security::project::ProjectTrustStore::default();
        trust
            .decide(
                path.clone(),
                crate::security::project::TrustDecision::Trusted,
                None,
            )
            .unwrap();
        service.set_project_trust_store(trust, None);
        service.set_pane_current_working_directory("%1", path.clone());
        service.set_pane_environment_signature_for_tests(
            "%1",
            mez_agent::EnvironmentSignature::new(
                "linux",
                "x86_64",
                None,
                "fixture-host",
                "fixture-user",
                None,
                "/bin/sh",
                mez_agent::ShellClassification::PosixSh,
                None,
                Some("/usr/bin:/bin".into()),
                path.to_string_lossy(),
                None,
                false,
                None,
                Vec::new(),
            )
            .unwrap(),
        );
        service.enable_runtime_budget_membership_for_tests();
        let preparation = service.prepare_agent_provider_work(&turn).unwrap();
        let prepared = RuntimeSessionService::execute_agent_provider_preparation(preparation).await;
        service.apply_agent_provider_preparation(prepared).unwrap();
        let original = service.agent_turn_ledger().turn(&turn).unwrap().clone();
        let (member, _) = store
            .budget_membership(&original.conversation_id)
            .unwrap()
            .unwrap();
        let operation = BudgetPolicyPublication {
            namespace: member.namespace.clone(),
            id: BudgetReceiptId::new("readiness-probe-policy").unwrap(),
            expected_revision: 0,
            previous_digest: "a".repeat(64),
            proposed: BudgetConfigPolicy {
                source: "primary".into(),
                digest: "b".repeat(64),
                limits: BudgetLimits {
                    input: if exhausted {
                        TokenLimit::limited(0).unwrap()
                    } else {
                        TokenLimit::Unlimited
                    },
                    output: TokenLimit::Unlimited,
                },
            },
            supersedes: None,
        };
        store.begin_budget_policy_publication(&operation).unwrap();
        store
            .reconcile_budget_policy_publication(&operation, &operation.proposed.digest)
            .unwrap();
        let (instance, mut process) = service
            .take_running_pane_process_instances_for_adapter(1)
            .unwrap()
            .pop()
            .unwrap();
        service.set_pane_process_executable_for_tests("%1", "/bin/sh");
        service.set_pane_readiness("%1", mez_agent::PaneReadinessState::PromptCandidate);
        let _ = service.drain_pane_io_transition();
        let request = service.primary_path_resolution_request("%1").unwrap();
        let needs_probe = request.as_ref().is_some_and(|request| {
            service
                .path_scopes_for_pane_request("%1", request)
                .unwrap()
                .is_none()
        });
        qualify_readiness_pause(&mut service, &agent, &turn, exhausted).await;
        let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let control = async {
            let claim = handle
                .claim_configured_agent_provider_task(agent.clone(), turn.clone())
                .await;
            let effects = handle
                .drain_pane_process_io_side_effects(instance.clone(), 64)
                .await;
            let again = handle
                .claim_configured_agent_provider_task(agent.clone(), turn.clone())
                .await;
            let duplicate = handle
                .drain_pane_process_io_side_effects(instance.clone(), 64)
                .await;
            let lane_while_held = handle.drain_agent_provider_dispatch_side_effects(64).await;
            let release = if exhausted {
                // Publish an insufficient edit first, then a sufficient one.
                // Exercise the same no-notice maintenance RPC as the driver;
                // neither observation is allowed to send bytes itself.
                let publish = |input, output| {
                    let operation =
                        crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
                            id: crate::storage::token_usage::new_token_usage_event_id(),
                            namespace: member.namespace.clone(),
                            root: member.root.clone(),
                            input: Some(mez_agent::token_budget::BudgetOverride::Explicit(input)),
                            output: Some(mez_agent::token_budget::BudgetOverride::Explicit(output)),
                        };
                    let store = store.clone();
                    tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
                };
                publish(TokenLimit::Unlimited, TokenLimit::limited(0).unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                handle
                    .refresh_held_provider_budget_activity()
                    .await
                    .unwrap();
                let insufficient = handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await
                    .unwrap();
                if supervised {
                    let retirement =
                        super::super::service_retirement::AgentProviderServiceRetirement::new(
                            handle.clone(),
                        );
                    let driver_handle = handle.clone();
                    let work = retirement.work();
                    retirement
                        .start_driver(async move {
                            super::super::run_async_agent_provider_service_owned(
                                &driver_handle,
                                Default::default(),
                                |_, _| false,
                                work,
                            )
                            .await
                        })
                        .await
                        .unwrap();
                    publish(TokenLimit::Unlimited, TokenLimit::Unlimited)
                        .await
                        .unwrap()
                        .unwrap();
                    // Its own paced maintenance must discover the revision.
                    // The held adapter records the driver-claimed write but
                    // never delivers it or produces a readiness receipt.
                    let issued = tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let effects = handle
                                .drain_pane_process_io_side_effects(instance.clone(), 64)
                                .await
                                .unwrap();
                            if !effects.is_empty() {
                                break effects;
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await;
                    let retired = retirement.retire().await;
                    let duplicate = handle
                        .drain_pane_process_io_side_effects(instance.clone(), 64)
                        .await
                        .unwrap();
                    (None, Some((insufficient, issued, retired, duplicate)))
                } else {
                    publish(TokenLimit::Unlimited, TokenLimit::Unlimited)
                        .await
                        .unwrap()
                        .unwrap();
                    handle
                        .refresh_held_provider_budget_activity()
                        .await
                        .unwrap();
                    let before_claim = handle
                        .drain_pane_process_io_side_effects(instance.clone(), 64)
                        .await
                        .unwrap();
                    let offers = handle
                        .drain_agent_provider_dispatch_side_effects(64)
                        .await
                        .unwrap();
                    let issued = if matches!(offers.as_slice(), [RuntimeSideEffect::DispatchAgentProvider { agent_id, turn_id }] if agent_id == &agent && turn_id == &turn)
                    {
                        let dispatch = handle
                            .claim_configured_agent_provider_task(agent.clone(), turn.clone())
                            .await
                            .unwrap();
                        assert!(dispatch.is_none());
                        handle
                            .drain_pane_process_io_side_effects(instance.clone(), 64)
                            .await
                            .unwrap()
                    } else {
                        Vec::new()
                    };
                    (Some((insufficient, before_claim, offers, issued)), None)
                }
            } else {
                (None, None)
            };
            let after_receipt = if !exhausted {
                let operation =
                    crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
                        id: crate::storage::token_usage::new_token_usage_event_id(),
                        namespace: member.namespace.clone(),
                        root: member.root.clone(),
                        input: Some(mez_agent::token_budget::BudgetOverride::Explicit(
                            TokenLimit::limited(0).unwrap(),
                        )),
                        output: None,
                    };
                let store = store.clone();
                tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(handle.reconcile_budget_activity(&turn).await.unwrap());
                let held_before = handle
                    .budget_activity_has_only_numeric_hold_for_tests(&turn)
                    .await
                    .unwrap();
                let marker = effects
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find_map(|effect| match effect {
                        RuntimeSideEffect::PaneProcessIo {
                            effect:
                                crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                            ..
                        } => delivery.delivery_id.as_deref(),
                        _ => None,
                    })
                    .expect("original probe delivery marker");
                // These are simulated receipts from the held adapter, not
                // evidence that a shell received or executed the wrapper.
                let identity =
                    format!("mez_marker={marker};mez_turn={turn};mez_agent={agent};mez_pane=%1");
                let mut start_effects = Vec::new();
                let mut after_first_end = None;
                for (index, phase) in ["C", "D;0", "D;0"].into_iter().enumerate() {
                    let mut batch = RuntimeEventBatch::new();
                    batch.push(RuntimeEvent::PaneProcess {
                        instance: instance.clone(),
                        event: crate::runtime::PaneProcessEvent::Pane(
                            crate::runtime::PaneEvent::Output {
                                pane_id: "%1".into(),
                                bytes: format!("\x1b]133;{phase};{identity}\x1b\\").into_bytes(),
                            },
                        ),
                    });
                    handle.submit_runtime_events(batch).await.unwrap();
                    if index == 0 {
                        start_effects = handle
                            .drain_pane_process_io_side_effects(instance.clone(), 64)
                            .await
                            .unwrap();
                    } else if index == 1 {
                        let snapshot = handle.pane_certification_snapshot("%1").await.unwrap();
                        after_first_end =
                            Some((snapshot.readiness, snapshot.running_shell_transactions));
                    }
                }
                let next = handle
                    .claim_configured_agent_provider_task(agent.clone(), turn.clone())
                    .await
                    .unwrap();
                let lane = handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await
                    .unwrap();
                let pane = handle
                    .drain_pane_process_io_side_effects(instance.clone(), 64)
                    .await
                    .unwrap();
                Some((
                    marker.to_owned(),
                    start_effects,
                    next.is_none(),
                    lane,
                    pane,
                    held_before,
                    after_first_end,
                ))
            } else {
                None
            };
            (
                claim,
                effects,
                again,
                duplicate,
                lane_while_held,
                release,
                after_receipt,
                handle.shutdown().await,
            )
        };
        let (
            (claim, effects, again, duplicate, lane_while_held, release, after_receipt, shutdown),
            mut exit,
        ) = tokio::join!(control, actor.run());
        let pending = exit.service.agent_provider_task_is_pending(&turn);
        let claimed = exit.service.agent_provider_task_is_claimed(&turn);
        let has_readiness_probe = exit.service.turn_has_running_readiness_probe(&turn);
        let probe_targets = exit
            .service
            .running_shell_transaction_targets_for_turn(&turn);
        let readiness = exit.service.pane_readiness_state("%1");
        let budget_held = exit
            .service
            .budget_activity_has_only_numeric_hold_for_tests(&turn);
        process.terminate(Duration::from_millis(100)).unwrap();
        exit.service.terminate_all_pane_processes().unwrap();
        drop((exit, handle));
        root.cleanup();

        shutdown.unwrap();
        assert!(
            needs_probe,
            "fixture must require uncached scope resolution"
        );
        assert!(claim.unwrap().is_none() && again.unwrap().is_none());
        assert!(pending && !claimed);
        let pane_effects = |effects: Vec<RuntimeSideEffect>| {
            effects
                .into_iter()
                .filter(|effect| {
                    matches!(
                        effect,
                        RuntimeSideEffect::PaneProcessIo {
                            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { .. },
                            ..
                        }
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pane_effects(effects.unwrap()).len(),
            usize::from(!exhausted)
        );
        assert!(pane_effects(duplicate.unwrap()).is_empty());
        assert!(lane_while_held.unwrap().is_empty());
        if let Some((marker, start_effects, no_claim, lane, pane, held_before, after_first_end)) =
            after_receipt
        {
            assert!(
                held_before && budget_held,
                "the numeric hold must be observed without an operational failure before and after receipts"
            );
            assert_eq!(
                after_first_end,
                Some((mez_agent::PaneReadinessState::Ready, 0))
            );
            // Start releases the original paced payload even though the root
            // now denies new work. End must not release any further writes.
            let payloads = pane_effects(start_effects);
            let [
                RuntimeSideEffect::PaneProcessIo {
                    instance: target,
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                },
            ] = payloads.as_slice()
            else {
                panic!("start must release exactly one original probe payload");
            };
            assert_eq!(target, &instance);
            assert_eq!(delivery.delivery_id.as_deref(), Some(marker.as_str()));
            assert_eq!(
                delivery.pacing,
                mez_mux::process::ShellInputPacing::ReceiverAcknowledged
            );
            assert!(no_claim, "the receipt must not admit inference");
            assert!(
                !lane.iter().any(|effect| matches!(effect,
                    RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } if turn_id == &turn
                )),
                "the exhausted turn must not be offered for inference"
            );
            assert!(
                pane_effects(pane).is_empty(),
                "the receipt must not authorize another pane write"
            );
            assert!(!has_readiness_probe && probe_targets.is_empty());
            assert_eq!(readiness, mez_agent::PaneReadinessState::Ready);
        }
        if let Some((insufficient, before_claim, offers, issued)) = release.0 {
            assert!(insufficient.is_empty());
            assert!(pane_effects(before_claim).is_empty());
            assert_eq!(offers.len(), 1, "lift must reoffer the original turn");
            assert_eq!(pane_effects(issued).len(), 1);
        }
        if let Some((insufficient, issued, retired, duplicate)) = release.1 {
            assert!(insufficient.is_empty());
            assert_eq!(retired.unwrap(), 0, "readiness must not execute inference");
            let writes = pane_effects(issued.expect("supervised release must enqueue"));
            let [
                RuntimeSideEffect::PaneProcessIo {
                    instance: target,
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                },
            ] = writes.as_slice()
            else {
                panic!("supervised release must enqueue exactly one shell write");
            };
            assert!(has_readiness_probe);
            let [(marker, pane)] = probe_targets.as_slice() else {
                panic!("the original turn must retain exactly one readiness probe");
            };
            assert_eq!(pane, "%1");
            assert_eq!(target, &instance);
            assert_eq!(delivery.delivery_id.as_deref(), Some(marker.as_str()));
            assert!(pane_effects(duplicate).is_empty());
        }
    }
}

/// Exercise the same writer and adoption methods used by the actor RPC, but
/// retain the work or result across a full human Pause/Resume cycle.
async fn qualify_readiness_pause(
    service: &mut RuntimeSessionService,
    agent: &AgentId,
    turn: &str,
    exhausted: bool,
) {
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let cases: &[bool] = if exhausted { &[false] } else { &[true, false] };
    for &pause_before_writer in cases {
        let work = service
            .prepare_pending_agent_provider_work(agent, turn)
            .unwrap()
            .unwrap();
        assert!(work.budget_readiness.is_some());
        let (work, result) = if pause_before_writer {
            (Some(work), None)
        } else {
            (
                None,
                Some(RuntimeSessionService::execute_agent_provider_preparation(work).await),
            )
        };
        let target = service
            .capture_agent_lifecycle_target(&primary, "%1")
            .unwrap();
        let generation = service
            .pause_agent_lifecycle_target(&primary, &target)
            .unwrap();
        assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));
        let target = service
            .capture_agent_lifecycle_target(&primary, "%1")
            .unwrap();
        assert!(
            service
                .resume_agent_lifecycle_target(&primary, &target, generation)
                .unwrap()
        );
        // The outstanding root observation still fences reacquisition even
        // after Resume has removed the independent human pause.
        assert_eq!(
            service.agent_turn_ledger().turn(turn).unwrap().state,
            AgentTurnState::Blocked
        );
        let mut result = match (work, result) {
            (Some(work), None) => {
                RuntimeSessionService::execute_agent_provider_preparation(work).await
            }
            (None, Some(result)) => result,
            _ => unreachable!("exactly one readiness work stage is held"),
        };
        let claim = result.budget_readiness.take().unwrap().unwrap();
        assert_eq!(
            claim.writer_claimed_for_tests(),
            !pause_before_writer && !exhausted
        );
        assert_eq!(claim.writer_numerically_denied_for_tests(), exhausted);
        service
            .finish_budget_provider_readiness_claim(agent, turn, *claim)
            .unwrap();
        assert_eq!(
            service.agent_turn_ledger().turn(turn).unwrap().state,
            if exhausted {
                AgentTurnState::Blocked
            } else {
                AgentTurnState::Running
            }
        );
        assert!(service.agent_provider_task_is_pending(turn));
        assert!(!service.pane_readiness_override_has_pending_probe("%1"));
        assert_eq!(
            service.pane_readiness_state("%1"),
            mez_agent::PaneReadinessState::PromptCandidate
        );
        assert!(
            !service
                .drain_pane_io_transition()
                .side_effects
                .iter()
                .any(|effect| matches!(
                    effect,
                    RuntimeSideEffect::PaneProcessIo {
                        effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { .. },
                        ..
                    }
                ))
        );
    }
}

/// A previously offered action is not an issued effect. Lowering after response
/// adoption must fence the real native claim, retaining it for a sufficient edit.
#[tokio::test]
async fn budget_completed_response_prepared_native_claim_rechecks_lowered_policy() {
    Box::pin(qualify(CompletionCase::ClaimRecross)).await;
}

/// A descriptive read can pass a reserved SQLite writer. Native effect
/// admission must instead order after that writer, without issuing the offer.
#[tokio::test]
async fn budget_completed_response_native_claim_orders_after_existing_writer() {
    Box::pin(qualify(CompletionCase::ClaimWriterContention)).await;
}

/// An approved fetch is still only an offer until its budget claim is ordered
/// against the original accounting writer. The HTTP effect must happen once.
#[tokio::test]
async fn budget_completed_response_external_claim_orders_after_existing_writer() {
    Box::pin(qualify(CompletionCase::ExternalWriterContention)).await;
}

/// Qualify the real search offer and actor claim without starting the fixed
/// public search transport. Fetch and MCP cases exercise physical dispatch.
#[tokio::test]
async fn budget_completed_response_search_claim_refuses_equality_then_transfers_once() {
    Box::pin(qualify(CompletionCase::SearchClaim)).await;
}

#[tokio::test]
async fn budget_completed_response_mcp_claim_uses_physical_discovery_and_writer_order() {
    for mode in [
        CompletionCase::McpWriterContention,
        CompletionCase::McpBeforeRecross,
        CompletionCase::McpPostFence,
        CompletionCase::McpSchemaDrift,
        CompletionCase::McpStop,
    ] {
        Box::pin(qualify(mode)).await;
    }
}

/// Stop must not discard the result of an already-issued physical call after
/// it has completed but before the actor has received its outcome.
#[tokio::test]
async fn budget_issued_mcp_result_is_retained_when_stopped_before_handoff() {
    Box::pin(qualify(CompletionCase::McpStopBeforeHandoff)).await;
}

/// An exact joined completion refused by required audit must not escape
/// through the shared worker retirement boundary or repeat the exchange.
#[tokio::test]
async fn budget_issued_mcp_required_audit_refusal_stays_local() {
    Box::pin(qualify(CompletionCase::McpRequiredAuditRefusal)).await;
}

#[tokio::test]
async fn budget_issued_fetch_required_audit_refusal_stays_local() {
    Box::pin(qualify(CompletionCase::FetchRequiredAuditRefusal)).await;
}

/// Stop can retire live backing; verify the original canonical occurrence
/// and its causal evidence in the archive reached by the actual writer.
fn assert_budget_external_audit_refusal_archive(
    (store, conversation, agent, pane): (
        crate::storage::transcript::AgentTranscriptStore,
        String,
        String,
        String,
    ),
    (turn, action, attempt): &(String, String, String),
    mcp: bool,
) {
    use mez_agent::ContextSourceKind;
    use mez_agent::transcript::{
        TranscriptContextEvent, TranscriptContextRecord, TranscriptSettlementAudit,
    };

    let rows = store.inspect(&conversation).unwrap();
    let records = rows
        .iter()
        .filter(|row| {
            row.conversation_id == conversation
                && row.turn_id == *turn
                && row.agent_id == agent
                && row.pane_id == pane
        })
        .filter_map(|row| TranscriptContextRecord::from_transcript_content(&row.content).unwrap())
        .collect::<Vec<_>>();
    let result_label = format!("action result {action}");
    let results = records
        .iter()
        .filter_map(|record| match record.event() {
            TranscriptContextEvent::ExecutionBlock {
                source: ContextSourceKind::ActionResult,
                execution_group_id: Some(group),
                label,
                content,
                ..
            } if label == &result_label => Some((group, content)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [(group, content)] = results.as_slice() else {
        panic!("the original external action must have exactly one canonical result");
    };
    let (kind, body) = if mcp {
        ("mcp_call", "original MCP result")
    } else {
        ("fetch_url", "original")
    };
    assert!(content.starts_with(&format!("[action_result {action} {kind} succeeded]\n")));
    assert!(content.lines().any(|line| line == body));
    let exact_attempt = serde_json::json!([action, attempt]);
    let mut refusal_records = 0;
    let canonical = records.iter().filter_map(|record| {
        let TranscriptContextEvent::ExecutionBlock {
            source: ContextSourceKind::CommittedEvidence,
            label,
            content,
            ..
        } = record.event()
        else {
            return None;
        };
        (label == "completion settlement evidence v1")
            .then(|| serde_json::from_str::<serde_json::Value>(content).unwrap())
    });
    let audit = rows.iter().filter_map(|row| {
        if row.conversation_id != conversation
            || row.turn_id != *turn
            || row.agent_id != agent
            || row.pane_id != pane
        {
            return None;
        }
        let audit = TranscriptSettlementAudit::decode(&row.content).unwrap()?;
        audit.validate_row(row).unwrap();
        Some(serde_json::from_str::<serde_json::Value>(audit.evidence()).unwrap())
    });
    for evidence in canonical.chain(audit) {
        let settlement = &evidence["completion_settlement"];
        if settlement["group"] != group.as_str() {
            continue;
        }
        let failures = settlement["required_failures"].as_array().unwrap();
        let Some(first) = failures.first() else {
            continue;
        };
        assert_eq!(settlement["turn_id"], *turn);
        assert_eq!(
            first,
            &serde_json::json!({
                "stage":"external_audit_policy_refused", "error_kind":"forbidden",
                "action_id":action, "attempt":attempt,
            })
        );
        for field in [
            "issued_attempts",
            "retained_delivery_ids",
            "context_committed_ids",
        ] {
            assert_eq!(settlement[field], serde_json::json!([exact_attempt]));
        }
        assert_eq!(settlement["automatic_replay_allowed"], false);
        refusal_records += 1;
    }
    assert!(
        refusal_records > 0,
        "the original group must archive its refusal"
    );
}

/// A failed physical append must not release the original joined result.
#[tokio::test]
async fn budget_issued_mcp_archive_refusal_retains_original_result() {
    Box::pin(qualify(CompletionCase::McpStopArchiveRefused)).await;
}

/// A physical request interrupted while awaiting its response is not a result
/// or evidence that the remote operation did not happen.
#[tokio::test]
async fn budget_issued_mcp_stop_before_response_retains_uncertainty() {
    Box::pin(qualify(CompletionCase::McpStopBeforeResponse)).await;
}

#[tokio::test]
async fn budget_issued_mcp_stdio_cleanup_alone_does_not_release_raw_result() {
    Box::pin(qualify_with_stdio(
        CompletionCase::McpStopBeforeHandoff,
        true,
    ))
    .await;
}

#[tokio::test]
async fn budget_issued_mcp_stdio_archive_ack_alone_does_not_release_raw_result() {
    Box::pin(qualify_with_stdio(
        CompletionCase::McpStdioArchiveFirst,
        true,
    ))
    .await;
}

/// A failed signal cannot qualify as clean even when the child exits on EOF.
#[tokio::test]
async fn budget_issued_mcp_stdio_signal_failure_survives_reap_and_archive_ack() {
    Box::pin(qualify_with_stdio(
        CompletionCase::McpStdioSignalFailure,
        true,
    ))
    .await;
}

/// Reaping an unanswered exchange cannot synthesize a result or clear uncertainty.
#[tokio::test]
async fn budget_issued_mcp_stdio_stop_reaps_without_inventing_a_result() {
    Box::pin(qualify_with_stdio(
        CompletionCase::McpStopBeforeResponse,
        true,
    ))
    .await;
}

/// Closing the final reply before actor admission must leave the offer unissued.
#[tokio::test]
async fn budget_external_claim_closed_reply_preserves_original_offer() {
    Box::pin(qualify(CompletionCase::ExternalClaimClosedReply)).await;
}

/// An adopted HTTP dispatch dropped before enrollment never ran an exchange.
#[tokio::test]
async fn budget_external_abandoned_dispatch_retires_on_stop() {
    Box::pin(qualify(CompletionCase::ExternalDispatchAbandoned)).await;
}

/// The original cleanup timer must also observe a loss after Stop.
#[tokio::test]
async fn budget_external_stopped_dispatch_retires_after_abandonment() {
    Box::pin(qualify(CompletionCase::ExternalDispatchAbandonedAfterStop)).await;
}

#[tokio::test]
async fn budget_completed_response_external_claim_boundary_and_withdrawal_are_once_only() {
    for mode in [
        CompletionCase::ExternalBeforeRecross,
        CompletionCase::ExternalClaimDrop,
        CompletionCase::ExternalCaptureDrop,
        CompletionCase::ExternalObserverDrop,
        CompletionCase::ExternalPause,
        CompletionCase::ExternalStop,
    ] {
        Box::pin(qualify(mode)).await;
    }
}

/// A native claim linearizes before the later policy writer, even if actor
/// handoff follows it. Dropped untransferred claims instead release only their
/// original reservation and leave the offer eligible for a fresh claim.
#[tokio::test]
async fn budget_completed_response_native_claim_boundary_and_withdrawal_are_once_only() {
    for mode in [
        CompletionCase::NativeClaimBeforeRecross,
        CompletionCase::NativeClaimDrop,
        CompletionCase::NativeCaptureDrop,
        CompletionCase::NativeReadObserverDrop,
    ] {
        Box::pin(qualify(mode)).await;
    }
}

#[tokio::test]
async fn budget_completed_response_claimed_native_cannot_clear_human_pause() {
    Box::pin(qualify(CompletionCase::NativeClaimPause)).await;
}

/// Primary Pause may be accepted while the original shell result is held,
/// but Resume must not treat exhaustion or a completed effect as retirement.
#[tokio::test]
async fn budget_draining_native_result_allows_pause_but_not_early_resume() {
    Box::pin(qualify(CompletionCase::NativeHeldResultPause)).await;
}

/// Stop revokes the turn while the original issued shell worker still owns
/// its successful result. The actor reply is not a worker-retirement receipt.
#[tokio::test]
async fn budget_draining_native_result_allows_stop_before_worker_join() {
    Box::pin(qualify(CompletionCase::NativeHeldResultStop)).await;
}

#[tokio::test]
async fn budget_stopped_native_result_survives_archive_refusal() {
    Box::pin(qualify(CompletionCase::NativeHeldResultArchiveRefused)).await;
}

#[tokio::test]
async fn budget_completed_response_native_claim_cannot_revive_stopped_owner() {
    Box::pin(qualify(CompletionCase::NativeClaimStop)).await;
}

/// A native transaction can observe an internally valid but regressed account.
/// Adoption must preserve the previously observed integrity fence, not mistake
/// its acknowledgment for permission to transfer the original effect claim.
#[tokio::test]
async fn budget_completed_response_native_claim_refuses_regressed_account() {
    Box::pin(qualify(CompletionCase::NativeClaimRegression)).await;
}

#[tokio::test]
async fn budget_completed_response_capture_and_reader_refusal_retain_original_native_offer() {
    for mode in [CompletionCase::CaptureRefusal, CompletionCase::ReaderPanic] {
        Box::pin(qualify(mode)).await;
    }
}

#[tokio::test]
async fn budget_completed_response_stop_after_producer_release_refuses_actor_adoption() {
    Box::pin(qualify(CompletionCase::StopBeforeAdoption)).await;
}

#[tokio::test]
async fn budget_completed_response_rejects_nested_settlement_without_losing_original() {
    Box::pin(qualify(CompletionCase::EnvelopeRefusal)).await;
}

#[tokio::test]
async fn budget_completed_response_rejects_substituted_payload_and_expense() {
    Box::pin(qualify(CompletionCase::PayloadRefusal)).await;
}

#[tokio::test]
async fn budget_completed_response_human_pause_is_independent_in_both_release_orders() {
    for mode in [CompletionCase::BudgetFirst, CompletionCase::HumanFirst] {
        Box::pin(qualify(mode)).await;
    }
}

/// A genuine resume/timer adoption cannot authorize publication using the read
/// from before that adoption. Repark the same response, then execute it once.
#[tokio::test]
async fn budget_completed_response_policy_recross_after_timer_adoption_reparks_original() {
    Box::pin(qualify(CompletionCase::Recross)).await;
}

#[tokio::test]
async fn budget_completed_response_stop_after_timer_adoption_cannot_offer_candidate() {
    Box::pin(qualify(CompletionCase::StopAfterResume)).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompletionCase {
    Release,
    LateDraining,
    Stop,
    ReadFailure,
    Adopt,
    PaneContainment,
    PaneResolution,
    PaneResolutionHook,
    PaneCapability,
    PaneApproval,
    PaneApprovalReady,
    SearchWithPaneApproval,
    SuccessfulSearchWithPaneApproval,
    SearchSpawnConflictWithPaneApproval,
    FailedSearchWithSpawnAndPaneApproval,
    SearchShellConflictWithPaneApproval,
    SearchWithPaneDenial,
    FailedSearchWithPaneDenial,
    SearchPaneDenialAuditRefusal,
    SearchPaneDenialPhysicalAuditFailure,
    SearchPaneDenialProjectWriteFailure,
    SearchLocalFailureWithPaneApproval,
    UnavailableSearchWithPaneRedirect,
    PaneApprovalDetached,
    PaneApprovalReplacement,
    PaneApprovalDirectoryChanged,
    PaneApprovalSiblings,
    PaneApprovalModeChanged,
    PanePatchApproval,
    ClaimRecross,
    ClaimWriterContention,
    ExternalWriterContention,
    SearchClaim,
    McpWriterContention,
    McpBeforeRecross,
    McpPostFence,
    McpSchemaDrift,
    McpStop,
    McpRequiredAuditRefusal,
    FetchRequiredAuditRefusal,
    McpStopBeforeHandoff,
    McpStopArchiveRefused,
    McpStopBeforeResponse,
    McpStdioArchiveFirst,
    McpStdioSignalFailure,
    ExternalBeforeRecross,
    ExternalClaimDrop,
    ExternalClaimClosedReply,
    ExternalDispatchAbandoned,
    ExternalDispatchAbandonedAfterStop,
    ExternalCaptureDrop,
    ExternalObserverDrop,
    ExternalPause,
    ExternalStop,
    NativeClaimBeforeRecross,
    NativeHeldResultPause,
    NativeHeldResultStop,
    NativeHeldResultArchiveRefused,
    NativeClaimDrop,
    NativeCaptureDrop,
    NativeClaimPause,
    NativeClaimStop,
    NativeClaimRegression,
    NativeReadObserverDrop,
    CaptureRefusal,
    ReaderPanic,
    StopBeforeAdoption,
    EnvelopeRefusal,
    PayloadRefusal,
    BudgetFirst,
    HumanFirst,
    MonitorError,
    Recross,
    StopAfterResume,
}

#[tokio::test]
async fn budget_completed_response_native_monitor_error_retires_retained_writer() {
    Box::pin(qualify(CompletionCase::MonitorError)).await;
}

/// Runs the real original append/ACK owner, never fabricates a history receipt.
async fn settle_external_fixture_bookkeeping(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
) -> crate::Result<()> {
    run_fixture_bookkeeping(handle, false).await
}

const FIXTURE_BOOKKEEPING_DRAIN_LIMIT: usize = 64;

/// Drive the actual writer until the terminal result reaches disk. Scheduler
/// settlement only transfers archive custody; it does not acknowledge an append.
async fn wait_for_denial_archive(
    handle: &AsyncRuntimeSessionHandle,
    archive: &crate::storage::transcript::AgentTranscriptStore,
    conversation: &str,
    turn: &str,
) -> std::result::Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            settle_external_fixture_bookkeeping(handle)
                .await
                .map_err(|error| error.to_string())?;
            let rows = archive.inspect(conversation).map_err(|error| error.to_string())?;
            if rows.iter().any(|row| {
                row.conversation_id == conversation && row.turn_id == turn
                    && matches!(mez_agent::TranscriptContextEvent::from_transcript_content(&row.content),
                        Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
                            source: mez_agent::ContextSourceKind::ActionResult, content, ..
                        }) if content.lines().any(|line| line.starts_with("error: approval_disapproved ")))
            }) {
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| "original pane denial did not reach durable transcript".to_owned())?
}

async fn run_fixture_bookkeeping(
    handle: &AsyncRuntimeSessionHandle,
    expect_failure: bool,
) -> crate::Result<()> {
    let report = Box::pin(
        crate::host::async_runtime::run_async_persistence_side_effect_service(
            handle,
            crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                max_polls: 16,
                drain_limit: FIXTURE_BOOKKEEPING_DRAIN_LIMIT,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 16,
        ),
    )
    .await?;
    if (report.failed != 0) != expect_failure {
        return Err(MezError::invalid_state(format!(
            "original bookkeeping outcome: expect_failure={expect_failure}, polls={}, drained={}, completed={}, failed={}, submitted={}, applied={}",
            report.polls,
            report.drained,
            report.completed,
            report.failed,
            report.submitted_events,
            report.applied_events,
        )));
    }
    Ok(())
}

/// Disk receipt publication can precede actor adoption. Wait for the exact
/// append in the actor's drainable prefix before spending writer polls.
async fn wait_for_late_archive_append(
    handle: &AsyncRuntimeSessionHandle,
    conversation: &str,
    turn: &str,
    action: &str,
    attempt: &str,
    external: bool,
) -> crate::Result<()> {
    let mut watcher = handle.side_effect_delivery_watcher();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (conversation, turn, action, attempt) = (
                conversation.to_owned(),
                turn.to_owned(),
                action.to_owned(),
                attempt.to_owned(),
            );
            if handle
                .has_ready_transcript_append_for_tests(
                    FIXTURE_BOOKKEEPING_DRAIN_LIMIT,
                    move |row| {
                        if row.conversation_id != conversation || row.turn_id != turn {
                            return false;
                        }
                        let native;
                        let payload = if external {
                            let Some(payload) = row.content.strip_prefix(
                                "[late external action result after interruption/v1]",
                            ) else {
                                return false;
                            };
                            payload
                        } else {
                            native = mez_agent::TranscriptContextEvent::from_transcript_content(
                                &row.content,
                            );
                            let Some(mez_agent::TranscriptContextEvent::ExecutionBlock {
                                source: mez_agent::ContextSourceKind::TranscriptTool,
                                label,
                                content,
                                ..
                            }) = &native
                            else {
                                return false;
                            };
                            if label != "late native shell result after interruption" {
                                return false;
                            }
                            content
                        };
                        serde_json::from_str::<serde_json::Value>(payload).is_ok_and(|payload| {
                            payload["action_id"].as_str() == Some(action.as_str())
                                && payload["attempt"].as_str() == Some(attempt.as_str())
                        })
                    },
                )
                .await?
            {
                return Ok(());
            }
            watcher.changed().await.map_err(|_| {
                MezError::invalid_state("actor closed before late archive receipt admission")
            })?;
        }
    })
    .await
    .map_err(|_| MezError::invalid_state("original late archive append did not become drainable"))?
}

/// Reads the fixture's actual archive, not pending presentation or a candidate
/// handoff. The marker is emitted by the shell, not present in its command.
fn archived_native_result_count(
    store: &crate::storage::transcript::AgentTranscriptStore,
    conversation: &str,
    turn: &str,
) -> crate::Result<usize> {
    let rows = match store.inspect(conversation) {
        Ok(rows) => rows,
        Err(error) if error.kind() == mez_transcript_store::TranscriptStoreErrorKind::NotFound => {
            return Ok(0);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(rows
        .iter()
        .filter(|row| row.conversation_id == conversation && row.turn_id == turn)
        .filter_map(|row| mez_agent::TranscriptContextEvent::from_transcript_content(&row.content))
        .filter(|event| {
            matches!(event,
                mez_agent::TranscriptContextEvent::ExecutionBlock {
                    source: mez_agent::ContextSourceKind::ActionResult, content, ..
                } if content.contains("budget-archive-result")
            )
        })
        .count())
}

async fn assert_native_archive_after_join(
    handle: &AsyncRuntimeSessionHandle,
    store: &crate::storage::transcript::AgentTranscriptStore,
    conversation: &str,
    turn: &str,
) -> crate::Result<()> {
    assert_eq!(archived_native_result_count(store, conversation, turn)?, 0);
    settle_external_fixture_bookkeeping(handle).await?;
    assert_eq!(archived_native_result_count(store, conversation, turn)?, 1);
    assert!(handle.pending_agent_provider_tasks().await?.is_empty());
    Ok(())
}

/// The stopped turn may gain diagnostic evidence, not a successor or a new
/// native call/result pair. The emitted sentinel is absent from command text.
async fn assert_stopped_native_archive_after_join(
    handle: &AsyncRuntimeSessionHandle,
    store: &crate::storage::transcript::AgentTranscriptStore,
    conversation: &str,
    turn: &str,
    original: &crate::runtime::RuntimeNativeShellOutcome,
    refuse_archive: bool,
) -> crate::Result<()> {
    if refuse_archive {
        Box::pin(wait_for_late_archive_append(
            handle,
            conversation,
            turn,
            &original.action_id,
            &original.marker,
            false,
        ))
        .await?;
    }
    run_fixture_bookkeeping(handle, refuse_archive).await?;
    assert_original_native_turn_stopped(handle, turn).await;
    let mut duplicate = RuntimeEventBatch::new();
    duplicate.push(RuntimeEvent::NativeShell(original.clone()));
    assert_eq!(handle.submit_runtime_events(duplicate).await?.applied, 0);
    if !refuse_archive {
        settle_external_fixture_bookkeeping(handle).await?;
    }
    let rows = store.inspect(conversation)?;
    assert_eq!(
        rows.iter()
            .filter(|row| row.turn_id == turn && row.content.contains("budget-archive-result"))
            .count(),
        usize::from(!refuse_archive),
        "late native result archive count disagrees with the writer outcome"
    );
    Ok(())
}

/// Stops at actor-to-worker transfer: no request goes to the public search
/// endpoint, and the fixture's ordinary Stop retires the unstarted dispatch.
async fn qualify_search_claim(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    store: &crate::storage::token_usage::TokenUsageStore,
    turn: &str,
    action: &str,
) -> std::result::Result<crate::runtime::RuntimeApprovedExternalActionDispatch, String> {
    super::remember_retirement::publish_policy(
        store,
        "search-claim-equality",
        'e',
        BudgetLimits {
            input: TokenLimit::Unlimited,
            output: TokenLimit::Limited(3),
        },
    )
    .await;
    if handle
        .claim_approved_external_action(turn.into(), action.into())
        .await
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err("queued web search claimed at output equality".to_owned());
    }
    super::remember_retirement::publish_policy(
        store,
        "search-claim-release",
        'f',
        BudgetLimits::default(),
    )
    .await;
    let dispatch = handle
        .claim_approved_external_action(turn.into(), action.into())
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "original web search did not recover after lift".to_owned())?;
    if dispatch.turn.turn_id != turn
        || dispatch.action.id != action
        || dispatch.mcp.is_some()
        || !is_original_search(&dispatch.action.payload)
        || handle
            .claim_approved_external_action(turn.into(), action.into())
            .await
            .map_err(|error| error.to_string())?
            .is_some()
    {
        return Err("web search claim did not transfer the exact original offer once".to_owned());
    }
    Ok(dispatch)
}

fn is_original_search(payload: &mez_agent::AgentActionPayload) -> bool {
    matches!(payload, mez_agent::AgentActionPayload::WebSearch {
        query, domains, recency_days: None, max_results: None,
    } if query == "original budget fixture" && domains.is_empty())
}

struct PaneSearchTransport(Arc<AtomicUsize>, bool);

impl crate::integrations::http::AsyncProviderHttpTransport for PaneSearchTransport {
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
                status_code: if self.1 { 200 } else { 202 },
                headers: Default::default(),
                body: if self.1 {
                    r#"<a class="result__a" href="https://example.test/fixture">Offline result</a>"#
                        .into()
                } else {
                    String::new()
                },
            })
        })
    }
}

struct SearchPaneCase<'a> {
    unavailable: bool,
    success: bool,
    spawn_conflict: bool,
    capacity_pane: Option<&'a str>,
    retry_denial: bool,
    deny_audit_refused: bool,
    denial_audit_path: Option<&'a std::path::Path>,
    deny_project_write_failure: bool,
}

async fn settle_search_before_pane_approval(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    store: &crate::storage::token_usage::TokenUsageStore,
    turn: &str,
    case: SearchPaneCase<'_>,
) -> std::result::Result<(), String> {
    let SearchPaneCase {
        unavailable,
        success,
        spawn_conflict,
        capacity_pane,
        retry_denial,
        deny_audit_refused,
        denial_audit_path,
        deny_project_write_failure,
    } = case;
    let pending = pane_approval_control(
        handle,
        primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    let requests = pending["result"]["approvals"]
        .as_array()
        .expect("approval list envelope");
    let pane = requests
        .iter()
        .find(|request| request["action_kind"] == "shell_command")
        .expect("dependent pane approval");
    let early = pane_approval_control(
        handle,
        primary,
        "approval/decide",
        serde_json::json!({
            "approval_id":pane["id"], "decision":"approve", "idempotency_key":"premature-pane"
        }),
    )
    .await;
    assert!(early.get("error").is_some(), "{early}");
    if let Some(search) = requests
        .iter()
        .find(|request| request["action_kind"] == "web_search")
    {
        assert!(
            capacity_pane.is_none(),
            "capacity fixture must not reacquire for search approval"
        );
        let approved = pane_approval_control(handle, primary, "approval/decide", serde_json::json!({
            "approval_id":search["id"], "decision":"approve", "idempotency_key":"prerequisite-search"
        })).await;
        assert!(approved.get("error").is_none(), "{approved}");
    }
    settle_external_fixture_bookkeeping(handle)
        .await
        .map_err(|error| error.to_string())?;
    let offers = handle
        .drain_runtime_side_effects(256)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::DispatchApprovedExternalAction { turn_id, action_id }
                if turn_id == turn =>
            {
                Some(action_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [action] = offers.as_slice() else {
        return Err(format!("expected one search offer, got {offers:?}"));
    };
    if unavailable {
        for _ in 0..2 {
            assert!(
                handle
                    .claim_approved_external_action(turn.into(), action.clone())
                    .await
                    .unwrap()
                    .is_none(),
                "unavailable profile reached a worker"
            );
        }
        settle_external_fixture_bookkeeping(handle)
            .await
            .map_err(|error| error.to_string())?;
        let redirect = pane_approval_control(handle, primary, "approval/decide", serde_json::json!({
            "approval_id": pane["id"], "decision":"redirect", "instruction":"Use an offline alternative",
            "idempotency_key":"redirect-after-local-search-refusal"
        })).await;
        assert!(redirect.get("error").is_none(), "{redirect}");
        return Ok(());
    }
    let mut dispatch = qualify_search_claim(handle, store, turn, action).await?;
    assert!(dispatch.budget_custody.is_some() && dispatch.search_plan.is_some());
    let capacity_turn = if let Some(pane) = capacity_pane {
        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {pane}"))
            .await
            .unwrap();
        let sibling_submission = handle
            .execute_agent_shell_command(
                primary.clone(),
                "Hold scheduler capacity without provider I/O".into(),
            )
            .await
            .unwrap();
        settle_external_fixture_bookkeeping(handle)
            .await
            .map_err(|error| error.to_string())?;
        let tasks = handle.pending_agent_provider_tasks().await.unwrap();
        let task = tasks
            .into_iter()
            .find(|task| task.pane_id == pane)
            .unwrap_or_else(|| {
                panic!("independent running sibling on {pane}: {sibling_submission}")
            });
        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %1".into())
            .await
            .unwrap();
        Some(task.turn_id)
    } else {
        None
    };
    let redirect = pane_approval_control(
        handle,
        primary,
        "approval/decide",
        serde_json::json!({
            "approval_id":pane["id"], "decision":"redirect", "instruction":"Use an offline alternative",
            "idempotency_key":"redirect-during-issued-search"
        }),
    )
    .await;
    assert!(
        redirect["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("still in flight")),
        "{redirect}"
    );
    let mut deny = serde_json::json!({
        "approval_id":pane["id"], "decision":"disapprove",
        "idempotency_key":"deny-during-issued-search"
    });
    if denial_audit_path.is_some() {
        deny["scope"] = serde_json::json!({"persistence":"project"});
    }
    let denial = pane_approval_control(handle, primary, "approval/decide", deny.clone()).await;
    assert!(
        denial["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("still in flight")),
        "{denial}"
    );
    let pending = pane_approval_control(
        handle,
        primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    let pending_panes = requests
        .iter()
        .filter(|request| request["action_kind"] == "shell_command")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(pending_panes.len(), if retry_denial { 2 } else { 1 });
    assert_eq!(
        pending["result"]["approvals"],
        serde_json::json!(pending_panes)
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::new(std::sync::Mutex::new(None));
    dispatch.http_transport_for_tests = Some(Arc::new(PaneSearchTransport(calls.clone(), success)));
    dispatch.accepted_result_for_tests = Some(accepted.clone());
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let receipt = (turn.to_owned(), action.clone(), dispatch.attempt.clone());
    worker_ownership::spawn_owned_external_agent_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
    );
    let joined = tokio::time::timeout(Duration::from_secs(8), workers.join_next_with_id())
        .await
        .map_err(|_| "offline search worker did not finish".to_owned())?
        .expect("original search worker");
    let mut report = AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: RuntimeLifecycleState::Running,
    };
    record_owned_agent_provider_worker(
        joined,
        handle,
        &mut report,
        &mut owners,
        &ProviderObservationDrains::default(),
    )
    .await
    .map_err(|error| error.to_string())?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        accepted
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(owner, id, status)| owner == turn
                && id == action
                && *status
                    == if success {
                        mez_agent::ActionStatus::Succeeded
                    } else {
                        mez_agent::ActionStatus::Failed
                    })
    );
    if retry_denial {
        let sibling = capacity_turn.as_deref().expect("capacity holder");
        assert!(handle.agent_turn_is_running(sibling).await.unwrap());
        if !success {
            assert!(
                handle
                    .external_publication_held_for_tests(receipt)
                    .await
                    .unwrap(),
                "the issued failed result must still own the pane-first publication hold"
            );
        }
        if success && !deny_audit_refused {
            waiting::browser_input(handle, primary, b"/list-agents --all\r").await;
            waiting::browser_input(handle, primary, b"p").await;
            waiting::assert_browser_paused(handle, "%1", true).await;
            waiting::browser_input(handle, primary, b"\x1b").await;
        }
        let denial = pane_approval_control(handle, primary, "approval/decide", deny.clone()).await;
        if deny_audit_refused {
            assert_eq!(
                denial["error"]["message"],
                "injected applied disapproval audit refusal"
            );
            let replay = pane_approval_control(handle, primary, "approval/decide", deny).await;
            assert_eq!(denial["error"], replay["error"]);
            let pending = pane_approval_control(
                handle,
                primary,
                "approval/list",
                serde_json::json!({"state":"pending"}),
            )
            .await;
            assert_eq!(pending["result"]["approvals"], serde_json::json!([]));
            assert_eq!(
                handle
                    .provider_turn_state_and_ownership_for_tests(turn)
                    .await
                    .unwrap(),
                (Some(mez_agent::AgentTurnState::Blocked), (false, false)),
            );
            assert!(handle.agent_turn_is_running(sibling).await.unwrap());
            return Ok(());
        }
        assert!(denial.get("error").is_none(), "{denial}");
        let replay = pane_approval_control(handle, primary, "approval/decide", deny).await;
        assert_eq!(denial["result"], replay["result"], "{replay}");
        let pending = pane_approval_control(
            handle,
            primary,
            "approval/list",
            serde_json::json!({"state":"pending"}),
        )
        .await;
        assert_eq!(pending["result"]["approvals"], serde_json::json!([]));
        if let Some(path) = denial_audit_path {
            let project_config = path.parent().unwrap().join(".mezzanine/config.toml");
            assert!(!project_config.exists());
            // Make only this fixture's destination unwritable after the exact
            // decision commits. The ordered worker still owns the queued bytes.
            let result = if deny_project_write_failure {
                // Reading the uncreated config succeeds at admission. Only
                // the physical writer touches the obstructed publication lock.
                let project_dir = project_config.parent().unwrap();
                std::fs::create_dir_all(project_dir).unwrap();
                let lock = project_dir.join(".mez-config-write.lock");
                std::fs::create_dir(&lock).unwrap();
                let result = run_fixture_bookkeeping(handle, true).await;
                std::fs::remove_dir(&lock).unwrap();
                result
            } else {
                let original = std::fs::read(path).unwrap();
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
                let result = run_fixture_bookkeeping(handle, true).await;
                std::fs::remove_dir(path).unwrap();
                std::fs::write(path, &original).unwrap();
                result
            };
            result.map_err(|error| error.to_string())?;
            waiting::browser_input(handle, primary, b"/list-agents --all\r").await;
            waiting::assert_browser_paused(handle, "%1", true).await;
            waiting::browser_input(handle, primary, b"p").await;
            waiting::browser_input(handle, primary, b"\x1b").await;
            settle_external_fixture_bookkeeping(handle)
                .await
                .map_err(|error| error.to_string())?;
            let rows = std::fs::read_to_string(path).unwrap();
            assert!(
                !project_config.exists(),
                "failed persistence installed a project rule"
            );
            let applied_denials = rows
                .lines()
                .filter(|line| {
                    let row: serde_json::Value = serde_json::from_str(line).unwrap();
                    row["event_type"] == "approval"
                        && row["approval_state"] == "disapprove"
                        && row["outcome"] == "applied"
                })
                .count();
            assert_eq!(applied_denials, usize::from(deny_project_write_failure));
            assert_eq!(
                handle
                    .provider_turn_state_and_ownership_for_tests(turn)
                    .await
                    .unwrap(),
                (Some(mez_agent::AgentTurnState::Blocked), (false, false)),
            );
            assert!(handle.agent_turn_is_running(sibling).await.unwrap());
            return Ok(());
        }
        if success {
            settle_external_fixture_bookkeeping(handle)
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(
                handle
                    .provider_turn_state_and_ownership_for_tests(turn)
                    .await
                    .unwrap()
                    .0,
                Some(mez_agent::AgentTurnState::Blocked)
            );
            waiting::browser_input(handle, primary, b"/list-agents --all\r").await;
            waiting::assert_browser_paused(handle, "%1", true).await;
            waiting::browser_input(handle, primary, b"p").await;
            waiting::browser_input(handle, primary, b"\x1b").await;
        }
        if !success {
            // The timer owner consumes schedule/cancel pairs and fires the
            // current generation through the actor's real publication pump.
            let timers = Box::pin(
                crate::host::async_runtime::run_async_runtime_timer_side_effect_service(
                    handle,
                    crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 64,
                        drain_limit: 128,
                        idle_interval: Duration::from_millis(2),
                    },
                    crate::runtime::current_unix_millis(),
                    |_, _| false,
                ),
            );
            let report = tokio::time::timeout(Duration::from_secs(5), timers)
                .await
                .map_err(|_| "timer owner did not finish".to_owned())?
                .map_err(|error| error.to_string())?;
            assert!(report.fired > 0, "no actor timers fired: {report:?}");
        }
        settle_external_fixture_bookkeeping(handle)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            handle
                .provider_turn_state_and_ownership_for_tests(turn)
                .await
                .unwrap(),
            (Some(mez_agent::AgentTurnState::Failed), (false, false))
        );
        assert!(handle.agent_turn_is_running(sibling).await.unwrap());
        handle
            .execute_terminal_command(
                primary.clone(),
                format!("select-pane -t {}", capacity_pane.unwrap()),
            )
            .await
            .unwrap();
        handle
            .execute_agent_shell_command(primary.clone(), "/stop".into())
            .await
            .unwrap();
        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %1".into())
            .await
            .unwrap();
        return Ok(());
    }
    if let (Some(capacity_pane), Some(capacity_turn)) = (capacity_pane, capacity_turn) {
        assert!(handle.agent_turn_is_running(&capacity_turn).await.unwrap());
        assert!(handle.scheduler_reacquiring_for_tests(turn).await.unwrap());
        for decision in ["approve", "redirect", "disapprove"] {
            let mut params = serde_json::json!({
                "approval_id": pane["id"], "decision": decision,
                "idempotency_key": format!("{decision}-during-suffix-reacquisition")
            });
            if decision == "redirect" {
                params["instruction"] = "Wait for the original suffix".into();
            }
            let refusal = pane_approval_control(handle, primary, "approval/decide", params).await;
            assert!(
                refusal["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("waiting for turn capacity")),
                "{refusal}"
            );
        }
        let pending = pane_approval_control(
            handle,
            primary,
            "approval/list",
            serde_json::json!({"state":"pending"}),
        )
        .await;
        assert_eq!(
            pending["result"]["approvals"]
                .as_array()
                .unwrap()
                .as_slice(),
            std::slice::from_ref(pane)
        );
        assert!(handle.scheduler_reacquiring_for_tests(turn).await.unwrap());
        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {capacity_pane}"))
            .await
            .unwrap();
        handle
            .execute_agent_shell_command(primary.clone(), "/stop".into())
            .await
            .unwrap();
        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %1".into())
            .await
            .unwrap();
        assert!(!handle.agent_turn_is_running(&capacity_turn).await.unwrap());
    }
    if success && !spawn_conflict {
        // External ingress has handed off the original issue phase. Do not
        // drain its worker yet: Redirect must not change its predecessor.
        let redirect = pane_approval_control(handle, primary, "approval/decide", serde_json::json!({
            "approval_id":pane["id"], "decision":"redirect", "instruction":"Wait for the local result",
            "idempotency_key":"redirect-during-original-issue"
        })).await;
        assert!(
            redirect["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("still in flight")),
            "{redirect}"
        );
    }
    settle_external_fixture_bookkeeping(handle)
        .await
        .map_err(|error| error.to_string())?;
    let pending = pane_approval_control(
        handle,
        primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    assert!(
        pending["result"]["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|request| request["id"] == pane["id"])
    );
    Ok(())
}

/// Queue real auxiliary work for a separate root. Do not claim it until the
/// original shell result is held and its root is observed exhausted.
pub(in crate::host::async_runtime) fn queue_independent_title(
    service: &mut RuntimeSessionService,
    primary: &mez_core::ids::ClientId,
) -> (String, String) {
    let pane = service
        .session_mut_for_tests()
        .split_active_pane(primary, mez_mux::layout::SplitDirection::Vertical)
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume(pane.as_str())
        .unwrap()
        .session_id
        .clone();
    service.cancel_agent_session_title_task(&conversation);
    service
        .schedule_runtime_agent_session_title(&conversation, Some("Independent root progress"))
        .unwrap();
    let id = service
        .pending_agent_session_title_dispatch_id(&conversation)
        .unwrap()
        .to_owned();
    service
        .execute_terminal_command(primary, "select-pane -t %1")
        .unwrap();
    (conversation, id)
}

pub(in crate::host::async_runtime) async fn settle_independent_title_in_fixture(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    root: &BudgetMembership,
    title: (String, String),
) {
    let drains = ProviderObservationDrains::default();
    settle_independent_title(handle, &drains, root, title).await;
    assert!(drains.lock().unwrap().is_empty());
}

async fn settle_independent_title(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    drains: &ProviderObservationDrains,
    root_a: &BudgetMembership,
    (conversation, id): (String, String),
) {
    let mut title = handle
        .claim_agent_session_title_task(conversation.clone(), id)
        .await
        .unwrap()
        .expect("exhaustion of root A must not prevent root B from claiming");
    assert!(title.task.pane_process.is_none());
    let owner = title.budget_owner.as_ref().unwrap();
    assert_eq!(owner.member.namespace, root_a.namespace);
    assert_ne!(owner.member.root, root_a.root);
    let witness = owner
        .prepare_attempt(
            mez_agent::ModelTokenUsageKey::new(
                &title.task.request.provider,
                &title.task.request.model,
            ),
            BudgetAttemptPurpose::Title,
        )
        .unwrap();
    let attempt = title.task.attempt_id.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    title.provider = crate::runtime::RuntimeAgentProviderDispatchProvider::OpenAiCompatible(
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id(&title.task.request.provider)
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap())),
    );
    let reply = async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0; 4096];
            let read = socket.read(&mut chunk).await.unwrap();
            assert!(read > 0 && bytes.len() + read <= 1024 * 1024);
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let end = index + 4;
                let length: usize = std::str::from_utf8(&bytes[..index])
                    .unwrap()
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                assert!(length <= 1024 * 1024 - end);
                if bytes.len() >= end + length {
                    break;
                }
            }
        }
        let body = serde_json::json!({
            "model": "test-model",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {
                "role": "assistant", "content": "Independent root progress"
            }}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1},
        })
        .to_string();
        socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    };
    let worker = monitor_runtime_agent_session_title_dispatch(
        handle.clone(),
        title,
        drains.clone(),
        execute_runtime_agent_session_title_dispatch,
    );
    let (settled, replied) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::pin!(reply, worker);
        tokio::select! {
            biased;
            () = &mut reply => (worker.await, true),
            settled = &mut worker => (settled, false),
        }
    })
    .await
    .expect("root B did not settle while root A's result was held");
    let (event, _) = settled.unwrap().unwrap();
    assert!(
        matches!(
            &event,
            RuntimeEvent::AgentSessionTitle(AgentSessionTitleEvent::WorkerSettled {
                conversation_id, attempt_id, outcome: AgentSessionTitleOutcome::Generated(title), ..
            }) if conversation_id == &conversation && attempt_id == &attempt && title == "Independent root progress"
        ),
        "unexpected title outcome: {event:?}"
    );
    assert!(replied, "title settled without the physical response");
    // The monitor has joined the original producer and flushed its receipts.
    // Check the original root itself, not just a generated title or ingress OK.
    let observed = tokio::task::spawn_blocking(move || witness.observe_admission_wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        observed.known,
        UsageTotals {
            input: 2,
            output: 1
        }
    );
    assert!(!observed.root_outstanding);

    // No native pane process means no authority to install the generated title.
    // The original event still retires its title claim through ordinary ingress.
    let mut batch = RuntimeEventBatch::new();
    batch.push(event);
    assert_eq!(
        handle.submit_runtime_events(batch).await.unwrap().applied,
        0
    );
}

async fn assert_held_native_pause(
    handle: &AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
) {
    waiting::browser_input(handle, primary, b"/list-agents --all\r").await;
    waiting::browser_input(handle, primary, b"p").await;
    waiting::assert_browser_status(handle, "%1", "pausing").await;
    waiting::browser_input(handle, primary, b"p").await;
    let text = waiting::budget_notice_text(handle).await;
    assert!(
        text.contains("agent is still pausing; issued work has not settled"),
        "{text}"
    );
    waiting::assert_browser_status(handle, "%1", "pausing").await;
    waiting::browser_input(handle, primary, b"\x1b").await;
}

async fn assert_held_native_stop(
    handle: &AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    turn: &str,
) {
    let reply = handle
        .execute_agent_shell_command(primary.clone(), "/stop".into())
        .await
        .unwrap();
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["pane_id"], "%1");
    assert_eq!(reply["kind"], "mutated");
    assert_eq!(reply["command"], "stop");
    let body = reply["body"].as_str().unwrap();
    assert!(
        body.starts_with(&format!("turn_id={turn} state=cancelled ")),
        "{reply}"
    );
    assert_original_native_turn_stopped(handle, turn).await;
}

async fn assert_original_native_turn_stopped(handle: &AsyncRuntimeSessionHandle, turn: &str) {
    let (state, (pending, claimed)) = handle
        .provider_turn_state_and_ownership_for_tests(turn)
        .await
        .unwrap();
    assert_eq!(state, Some(mez_agent::AgentTurnState::Interrupted));
    assert!(
        !pending && !claimed,
        "stopped turn owns pending or claimed inference"
    );
    assert!(
        handle
            .pending_agent_provider_tasks()
            .await
            .unwrap()
            .is_empty(),
        "a successor is dispatchable after Stop"
    );
}

/// Send a substituted late delivery through the same actor ingress without
/// inflating the shared fixture's already-large async frame.
async fn assert_late_native_delivery_inert(
    handle: &AsyncRuntimeSessionHandle,
    original: &crate::runtime::RuntimeNativeShellOutcome,
    before_original: bool,
) {
    let mut outcome = original.clone();
    outcome.direct_workload_cleanup_verified = false;
    if !before_original {
        outcome.command.push_str(" # duplicate");
    }
    let mut batch = RuntimeEventBatch::new();
    batch.push(RuntimeEvent::NativeShell(outcome));
    assert_eq!(
        handle.submit_runtime_events(batch).await.unwrap().applied,
        0
    );
}

async fn qualify(mode: CompletionCase) {
    Box::pin(qualify_with_stdio(mode, false)).await;
}

/// Keep the actor and its large exit value off the fixture's polling stack.
fn spawn_completion_actor(
    service: crate::runtime::RuntimeSessionService,
) -> (
    AsyncRuntimeSessionHandle,
    tokio::task::JoinHandle<Box<crate::host::async_runtime::AsyncRuntimeActorExit>>,
) {
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let run = Box::pin(actor.run());
    (handle, tokio::spawn(async move { Box::new(run.await) }))
}

/// Issue a real accounted response under enabled audit, but leave its exact
/// bookkeeping offer unissued until the other pane's worker has been reaped.
async fn prepare_budget_audit_sibling(
    service: &mut RuntimeSessionService,
    primary: &mez_core::ids::ClientId,
    member: &BudgetMembership,
    usage: &TokenUsageStore,
    audit: &std::path::Path,
) -> (
    RuntimeSideEffect,
    crate::storage::transcript::AgentTranscriptStore,
    BudgetMembership,
) {
    service.use_provider_settlement_effect_adapter();
    let pane = service
        .split_pane_with_process(
            primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id
        .to_string();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume(&pane)
        .unwrap()
        .session_id
        .clone();
    service
        .execute_agent_shell_command(primary, "complete unaffected sibling")
        .unwrap();
    service.cancel_agent_session_title_task(&conversation);
    service
        .execute_terminal_command(primary, "select-pane -t %1")
        .unwrap();
    let task = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.pane_id == pane)
        .unwrap();
    let turn = task.turn_id;
    let agent = AgentId::opaque(task.agent_id).unwrap();
    let work = service.prepare_agent_provider_work(&turn).unwrap();
    let prepared = RuntimeSessionService::execute_agent_provider_preparation(work).await;
    service.apply_agent_provider_preparation(prepared).unwrap();
    let mut dispatch = service
        .claim_configured_agent_provider_task(&agent, &turn)
        .unwrap()
        .unwrap();
    let sibling = dispatch.budget_owner.as_ref().unwrap().member.clone();
    assert_eq!(sibling.namespace, member.namespace);
    assert_ne!(sibling.root, member.root);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    dispatch.provider = crate::runtime::RuntimeAgentProviderDispatchProvider::OpenAiCompatible(
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id("local-chat")
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap())),
    );
    service
        .record_claimed_agent_provider_task(&dispatch, 7, 30_000)
        .unwrap();
    dispatch.claim_generation = 7;
    service.record_transferred_provider_budget_root(
        turn.clone(),
        dispatch.claim_generation,
        (
            sibling.namespace.as_str().into(),
            sibling.root.as_str().into(),
        ),
        None,
    );
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
    let pending = PendingProviderWireObservations::default();
    let execute = execute_runtime_agent_provider_dispatch(dispatch, None, sender, pending.clone());
    let serve = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        super::inference_stop::read_request(&mut socket).await;
        let content = serde_json::json!({"rationale":"fixture", "actions":[{
            "type":"say", "status":"final", "text":"healthy sibling completed", "content_type":"text/plain; charset=utf-8"
        }]}).to_string();
        let body = serde_json::json!({"id":"sibling-completion", "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
        Ok::<(), MezError>(())
    };
    let observe = async {
        let observation = receiver
            .recv()
            .await
            .ok_or_else(|| MezError::invalid_state("sibling produced no wire observation"))?;
        pending.checkpoint(&observation).await?;
        let id = observation.request_id.clone();
        service.apply_provider_wire_request_observation(observation)?;
        pending.acknowledge(&id);
        Ok::<(), MezError>(())
    };
    let (outcome, (), ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(Box::pin(execute), serve, observe)
    })
    .await
    .expect("the original sibling request did not complete")
    .expect("sibling exchange failed");
    let RuntimeAgentProviderWorkerOutcome::Execution(execution) = outcome else {
        panic!("expected one original sibling execution");
    };
    assert_eq!(
        execution.terminal_state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(receiver.try_recv().is_err() && pending.snapshot().is_empty());
    assert_eq!(
        usage.budget_account(&sibling.root).unwrap().known,
        UsageTotals {
            input: 2,
            output: 1
        }
    );
    assert!(service.settle_provider_execution_usage(&agent, &turn, 7, &execution));
    assert!(
        service
            .apply_accounted_provider_completed_event(&agent, &turn, *execution)
            .await
            .unwrap()
    );
    let records = std::fs::read_to_string(audit).unwrap();
    assert_eq!(
        records
            .lines()
            .filter(|line| line.contains("provider_request")
                && line.contains(&turn)
                && line.contains("succeeded"))
            .count(),
        1
    );
    let [effect]: [_; 1] = service
        .drain_provider_settlement_transition()
        .side_effects
        .try_into()
        .expect("only the original sibling persistence offer");
    assert!(
        matches!(&effect, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn && work.turn.conversation_id == conversation && work.bookkeeping_read.is_some())
    );
    let store = service.agent_transcript_store().unwrap().clone();
    let held = ExternalRefusalSiblingArchive {
        store: store.clone(),
        conversation,
        turn,
    };
    assert!(
        !held.has_original_response().unwrap(),
        "the held offer must not already be durable"
    );
    (effect, store, sibling)
}

fn budget_receipts_for_root(store: &TokenUsageStore, member: &BudgetMembership) -> i64 {
    rusqlite::Connection::open(store.path())
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM budget_receipts r JOIN budget_attempts a ON a.id = r.attempt WHERE a.root = ?1",
            [member.root.as_str()],
            |row| row.get(0),
        )
        .unwrap()
}

async fn qualify_with_stdio(mode: CompletionCase, stdio_mcp: bool) {
    // Share the policy and real worker setup with the budget-only control.
    let refuse_mcp_audit = mode == CompletionCase::McpRequiredAuditRefusal;
    let refuse_fetch_audit = mode == CompletionCase::FetchRequiredAuditRefusal;
    let refuse_external_audit = refuse_mcp_audit || refuse_fetch_audit;
    let refuse_external_archive = mode == CompletionCase::McpStopArchiveRefused;
    let archive_before_stdio = mode == CompletionCase::McpStdioArchiveFirst;
    let stdio_signal_failure = mode == CompletionCase::McpStdioSignalFailure;
    let stop_mcp_before_handoff = mode == CompletionCase::McpStopBeforeHandoff
        || refuse_external_archive
        || archive_before_stdio
        || stdio_signal_failure;
    let stop_mcp_before_response = mode == CompletionCase::McpStopBeforeResponse;
    let pause_while_held = mode == CompletionCase::NativeHeldResultPause;
    let refuse_archive = mode == CompletionCase::NativeHeldResultArchiveRefused;
    let stop_while_held = mode == CompletionCase::NativeHeldResultStop || refuse_archive;
    let mode = if pause_while_held || stop_while_held {
        CompletionCase::NativeClaimBeforeRecross
    } else if stop_mcp_before_handoff || stop_mcp_before_response || refuse_mcp_audit {
        CompletionCase::McpBeforeRecross
    } else if refuse_fetch_audit {
        CompletionCase::ExternalBeforeRecross
    } else {
        mode
    };
    let mcp = matches!(
        mode,
        CompletionCase::McpWriterContention
            | CompletionCase::McpBeforeRecross
            | CompletionCase::McpPostFence
            | CompletionCase::McpSchemaDrift
            | CompletionCase::McpStop
    );
    let mcp_response_gate = (!stdio_mcp && mode == CompletionCase::McpBeforeRecross)
        .then(|| Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new())));
    let mcp_fixture = if mcp && !stdio_mcp {
        Some(super::mcp_claim::Fixture::start(mcp_response_gate.clone()).await)
    } else {
        None
    };
    let search = mode == CompletionCase::SearchClaim;
    let external = mcp
        || search
        || matches!(
            mode,
            CompletionCase::ExternalWriterContention
                | CompletionCase::ExternalBeforeRecross
                | CompletionCase::ExternalClaimDrop
                | CompletionCase::ExternalClaimClosedReply
                | CompletionCase::ExternalDispatchAbandoned
                | CompletionCase::ExternalDispatchAbandonedAfterStop
                | CompletionCase::ExternalCaptureDrop
                | CompletionCase::ExternalObserverDrop
                | CompletionCase::ExternalPause
                | CompletionCase::ExternalStop
        );
    let stop = matches!(mode, CompletionCase::Stop | CompletionCase::StopAfterResume);
    let read_failure = mode == CompletionCase::ReadFailure;
    let replace_approval = mode == CompletionCase::PaneApprovalReplacement;
    let detach_decider = mode == CompletionCase::PaneApprovalDetached;
    let change_directory = mode == CompletionCase::PaneApprovalDirectoryChanged;
    let competing_slots = mode == CompletionCase::PaneApprovalSiblings;
    let change_shell_mode = mode == CompletionCase::PaneApprovalModeChanged;
    let pane_patch_approval = mode == CompletionCase::PanePatchApproval;
    let unavailable_search = mode == CompletionCase::UnavailableSearchWithPaneRedirect;
    let local_failure = mode == CompletionCase::SearchLocalFailureWithPaneApproval;
    let failed_spawn = mode == CompletionCase::FailedSearchWithSpawnAndPaneApproval;
    let spawn_conflict =
        failed_spawn || mode == CompletionCase::SearchSpawnConflictWithPaneApproval;
    let shell_conflict = mode == CompletionCase::SearchShellConflictWithPaneApproval;
    let retry_denial = matches!(
        mode,
        CompletionCase::SearchWithPaneDenial
            | CompletionCase::FailedSearchWithPaneDenial
            | CompletionCase::SearchPaneDenialAuditRefusal
            | CompletionCase::SearchPaneDenialPhysicalAuditFailure
            | CompletionCase::SearchPaneDenialProjectWriteFailure
    );
    let deny_audit_refused = mode == CompletionCase::SearchPaneDenialAuditRefusal;
    let deny_audit_physical_failure = mode == CompletionCase::SearchPaneDenialPhysicalAuditFailure;
    let deny_project_write_failure = mode == CompletionCase::SearchPaneDenialProjectWriteFailure;
    let project_denial = deny_audit_physical_failure || deny_project_write_failure;
    let successful_search = mode == CompletionCase::SuccessfulSearchWithPaneApproval
        || local_failure
        || (spawn_conflict && !failed_spawn)
        || shell_conflict
        || deny_audit_refused
        || project_denial
        || mode == CompletionCase::SearchWithPaneDenial;
    let search_with_pane = mode == CompletionCase::SearchWithPaneApproval
        || unavailable_search
        || successful_search
        || failed_spawn
        || retry_denial;
    let ready_approval = mode == CompletionCase::PaneApprovalReady
        || search_with_pane
        || detach_decider
        || change_directory
        || competing_slots
        || change_shell_mode;
    let pane_approval = mode == CompletionCase::PaneApproval
        || replace_approval
        || ready_approval
        || pane_patch_approval;
    let resolver_hook = mode == CompletionCase::PaneResolutionHook;
    let pane_resolution = mode == CompletionCase::PaneResolution || resolver_hook;
    let pane_capability = mode == CompletionCase::PaneCapability;
    let pane_bubblewrap = pane_resolution || pane_capability;
    let adopt = matches!(
        mode,
        CompletionCase::Adopt
            | CompletionCase::PaneContainment
            | CompletionCase::PaneResolution
            | CompletionCase::PaneResolutionHook
            | CompletionCase::PaneCapability
            | CompletionCase::PaneApproval
            | CompletionCase::PaneApprovalReady
            | CompletionCase::SearchWithPaneApproval
            | CompletionCase::SuccessfulSearchWithPaneApproval
            | CompletionCase::SearchSpawnConflictWithPaneApproval
            | CompletionCase::FailedSearchWithSpawnAndPaneApproval
            | CompletionCase::SearchShellConflictWithPaneApproval
            | CompletionCase::SearchWithPaneDenial
            | CompletionCase::FailedSearchWithPaneDenial
            | CompletionCase::SearchPaneDenialAuditRefusal
            | CompletionCase::SearchPaneDenialPhysicalAuditFailure
            | CompletionCase::SearchPaneDenialProjectWriteFailure
            | CompletionCase::SearchLocalFailureWithPaneApproval
            | CompletionCase::UnavailableSearchWithPaneRedirect
            | CompletionCase::PaneApprovalDetached
            | CompletionCase::PaneApprovalReplacement
            | CompletionCase::PaneApprovalDirectoryChanged
            | CompletionCase::PaneApprovalSiblings
            | CompletionCase::PaneApprovalModeChanged
            | CompletionCase::PanePatchApproval
            | CompletionCase::ClaimRecross
            | CompletionCase::ClaimWriterContention
            | CompletionCase::ExternalWriterContention
            | CompletionCase::SearchClaim
            | CompletionCase::McpWriterContention
            | CompletionCase::McpBeforeRecross
            | CompletionCase::McpPostFence
            | CompletionCase::McpSchemaDrift
            | CompletionCase::McpStop
            | CompletionCase::ExternalBeforeRecross
            | CompletionCase::ExternalClaimDrop
            | CompletionCase::ExternalClaimClosedReply
            | CompletionCase::ExternalDispatchAbandoned
            | CompletionCase::ExternalDispatchAbandonedAfterStop
            | CompletionCase::ExternalCaptureDrop
            | CompletionCase::ExternalObserverDrop
            | CompletionCase::ExternalPause
            | CompletionCase::ExternalStop
            | CompletionCase::NativeClaimBeforeRecross
            | CompletionCase::NativeClaimDrop
            | CompletionCase::NativeCaptureDrop
            | CompletionCase::NativeClaimPause
            | CompletionCase::NativeClaimStop
            | CompletionCase::NativeClaimRegression
            | CompletionCase::NativeReadObserverDrop
            | CompletionCase::CaptureRefusal
            | CompletionCase::ReaderPanic
            | CompletionCase::StopBeforeAdoption
            | CompletionCase::EnvelopeRefusal
            | CompletionCase::PayloadRefusal
            | CompletionCase::BudgetFirst
            | CompletionCase::HumanFirst
            | CompletionCase::MonitorError
            | CompletionCase::Recross
    );
    let human = matches!(
        mode,
        CompletionCase::BudgetFirst | CompletionCase::HumanFirst
    );
    let Prepared {
        mut service,
        mut dispatch,
        store,
        member,
        mut root,
    } = prepared_case_with_mcp(
        BudgetLimits {
            input: TokenLimit::Limited(11),
            output: TokenLimit::Limited(3),
        },
        mcp_fixture.as_ref().map(|fixture| fixture.url.as_str()),
        mode == CompletionCase::McpBeforeRecross,
        stdio_mcp.then_some(stop_mcp_before_response),
    )
    .await;
    let audit_reload = if refuse_external_audit {
        let fixture_root = root.0.as_ref().unwrap();
        let config = fixture_root.join("completion-audit.toml");
        let audit = fixture_root.join("completion-audit.jsonl");
        let mut layers = service.config_layers().to_vec();
        assert_eq!(layers.len(), 1);
        layers[0].path = Some(config.clone());
        layers[0].text.push_str(&format!(
            "\n[audit]\nenabled=true\nrequired=true\npath={}\n",
            serde_json::to_string(&audit).unwrap(),
        ));
        let revoked = layers[0]
            .text
            .replace("[audit]\nenabled=true", "[audit]\nenabled=false");
        std::fs::write(&config, &layers[0].text).unwrap();
        service.replace_config_layers_async(layers).await.unwrap();
        Some((
            config,
            revoked,
            fixture_root.join("completion-audit-snapshots"),
        ))
    } else {
        None
    };
    if mode == CompletionCase::StopBeforeAdoption {
        // This fixture drives the already-prepared dispatch directly into the
        // monitor rather than receiving a claim reply. Record that transfer
        // only for this control; Release must isolate the parked-wait pin.
        service.record_transferred_provider_budget_root(
            dispatch.turn.turn_id.clone(),
            dispatch.claim_generation,
            (member.namespace.clone(), member.root.as_str().to_owned()),
            None,
        );
    }
    let resume_gate = if matches!(
        mode,
        CompletionCase::Recross | CompletionCase::StopAfterResume
    ) {
        let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        dispatch
            .budget_owner
            .as_mut()
            .unwrap()
            .gate_completion_resume_for_tests(gate.clone());
        Some(gate)
    } else {
        None
    };
    // Existing shell/fetch controls bypass interactive approval. MCP instead
    // exercises its configured allow policy without bypassing native checks.
    if adopt && !mcp && !pane_approval {
        service.permission_policy_mut().set_approval_bypass(true);
    } else if pane_approval {
        dispatch.permission_policy.set_approval_bypass(false);
        dispatch.permission_policy.approval_policy = mez_agent::ApprovalPolicy::Ask;
    }
    if shell_conflict {
        use mez_agent::permissions::{CommandRule, RuleDecision, RuleMatch};
        dispatch.permission_policy.add_rule(
            CommandRule::new(
                ["printf", "allowed-sibling"],
                RuleDecision::Allow,
                RuleMatch::Exact,
            )
            .unwrap(),
        );
    }
    if mode == CompletionCase::NativeClaimBeforeRecross {
        let mut layers = service.config_layers().to_vec();
        layers[0].text.push_str(
            "\n[hooks.pre_shell_observer]\nevent=\"pre_shell_command\"\nprogram=\"/missing/pre-shell-observer\"\non_failure=\"warn\"\n\n[hooks.post_shell_observer]\nevent=\"post_shell_command\"\nprogram=\"/missing/post-shell-observer\"\n",
        );
        service.replace_config_layers_async(layers).await.unwrap();
    }
    // Keep the real disposable PTY under this test's ownership. The actor
    // must queue any transfer to this exact generation; never run its bytes.
    let mut pane = if mode == CompletionCase::PaneContainment || pane_approval || pane_bubblewrap {
        let mut layers = service.config_layers().to_vec();
        assert_eq!(layers.len(), 1);
        assert!(layers[0].text.contains("shell_mode=\"native\""));
        layers[0].text = layers[0]
            .text
            .replace("shell_mode=\"native\"", "shell_mode=\"pane\"");
        if pane_bubblewrap {
            layers[0].text = layers[0].text.replace(
                "sandbox=\"policy-only\"\n",
                "sandbox=\"bubblewrap\"\nread_scopes=[\".\"]\nwrite_scopes=[\".\"]\nnetwork_policy=\"deny\"\n[permissions.bubblewrap]\nexecutable=\"/usr/bin/bwrap\"\nunavailable=\"fail\"\nnetwork=\"isolated\"\nenvironment=\"minimal\"\n",
            );
        }
        if resolver_hook {
            layers[0].text.push_str("\n[hooks.resolver_gate]\nevent=\"pre_shell_command\"\nprogram=\"/bin/false\"\non_failure=\"block\"\n");
        }
        if ready_approval {
            layers[0].text = layers[0].text.replace(
                "sandbox=\"policy-only\"",
                "sandbox=\"policy-only\"\nread_scopes=[\".\"]\nwrite_scopes=[\".\"]",
            );
        }
        if change_directory {
            layers[0].text = layers[0].text.replace(
                "[permissions]\n",
                "[permissions]\napproval_policy=\"ask\"\n",
            );
        }
        if unavailable_search {
            layers[0].text.push_str("\n[search]\ndefault_profile='work'\n[search.profiles.work]\nbackend='brave'\ncredential_ref='env:SYNTHETIC_BRAVE'\n");
        }
        if local_failure {
            dispatch.memory_actions_enabled = true;
            layers[0].text.push_str("\n[memory]\nenabled=false\n");
        }
        service.replace_config_layers_async(layers).await.unwrap();
        if unavailable_search {
            // The fixture prepared this dispatch before installing the named
            // profile. Mirror the normal dispatch snapshot for that profile.
            dispatch.builtin_search_revision = None;
        }
        service.clear_agent_shell_mode_override("%1");
        if pane_approval {
            service.permission_policy_mut().set_approval_bypass(false);
            if !change_directory {
                service
                    .set_pane_approval_policy_override("%1", Some(mez_agent::ApprovalPolicy::Ask));
            }
        }
        if pane_bubblewrap {
            service.permission_policy_mut().set_approval_bypass(true);
            dispatch.permission_policy.set_approval_bypass(true);
        }
        let mut signature = mez_agent::EnvironmentSignature::new(
            "linux",
            "x86_64",
            None,
            "fixture-host",
            "fixture-user",
            None,
            "/bin/sh",
            mez_agent::ShellClassification::PosixSh,
            None,
            Some("/usr/bin:/bin".into()),
            root.0.as_ref().unwrap().to_string_lossy(),
            None,
            false,
            None,
            Vec::new(),
        )
        .unwrap();
        if pane_capability {
            signature.user_id = Some(1000);
            signature.primary_group_id = Some(1000);
        }
        service.set_pane_environment_signature_for_tests("%1", signature);
        if ready_approval {
            service.set_pane_sandbox_override_for_tests(
                "%1",
                crate::runtime::SandboxConfig::PolicyOnly,
            );
        }
        if pane_capability || ready_approval {
            let request = service
                .primary_path_resolution_request("%1")
                .unwrap()
                .unwrap();
            let key = service.path_resolution_cache_key("%1", &request).unwrap();
            let resolver = mez_agent::shell::pane_path_resolution_command(
                &request,
                mez_agent::ShellClassification::PosixSh,
            )
            .unwrap();
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(resolver)
                .current_dir(root.0.as_ref().unwrap())
                .output()
                .unwrap();
            assert!(output.status.success());
            service
                .observe_path_resolution_transaction_end(
                    "fixture-primary-resolution",
                    "%1",
                    0,
                    key,
                    std::str::from_utf8(&output.stdout).unwrap(),
                    false,
                )
                .unwrap();
        }
        let mut processes = service
            .take_running_pane_process_instances_for_adapter(1)
            .unwrap();
        if ready_approval {
            // Match the resolver's physical directory after adapter handoff,
            // which records the original fixture process's directory.
            service.set_pane_current_working_directory(
                "%1",
                root.0.as_ref().unwrap().canonicalize().unwrap(),
            );
        }
        service.set_pane_process_executable_for_tests("%1", "/bin/sh");
        let readiness = if pane_bubblewrap || ready_approval {
            mez_agent::PaneReadinessState::Ready
        } else {
            mez_agent::PaneReadinessState::PromptCandidate
        };
        service.set_pane_readiness("%1", readiness);
        if unavailable_search || retry_denial {
            // The offline PTY stands in for an already-entered shell. The
            // approval can settle without starting shell bootstrap.
            service.enter_agent_subshell("%1");
        }
        let _ = service.drain_pane_io_transition();
        Some(processes.pop().unwrap())
    } else {
        None
    };
    if search_with_pane {
        service.set_config_root(root.0.as_ref().unwrap().clone());
    }
    if shell_conflict || retry_denial {
        use mez_agent::permissions::{CommandRule, RuleDecision, RuleMatch};
        // Search uses a fake transport below. Allow its network policy command
        // in this fixture so it can settle while the turn is still blocked.
        let rule = CommandRule::new(["curl"], RuleDecision::Allow, RuleMatch::Prefix).unwrap();
        dispatch.permission_policy.add_rule(rule.clone());
        service.permission_policy_mut().add_rule(rule);
    }
    let counter = root.0.as_ref().unwrap().join("retained-candidate-count");
    let changed_directory = change_directory.then(|| {
        let path = root.0.as_ref().unwrap().join("changed-directory");
        std::fs::create_dir(&path).unwrap();
        path.canonicalize().unwrap()
    });
    let command = if change_directory {
        "printf x >> retained-candidate-count; printf retained-native-candidate".to_owned()
    } else if mode == CompletionCase::NativeClaimBeforeRecross {
        format!(
            "printf x >> '{}'; printf 'retained-native-candidate budget-archive-\\162esult'",
            counter.display()
        )
    } else if adopt && !pane_capability {
        format!(
            "printf x >> '{}'; printf retained-native-candidate",
            counter.display()
        )
    } else {
        "printf retained-native-candidate".to_owned()
    };
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let (sibling, sibling_member) = if refuse_external_audit {
        let (effect, archive, sibling_member) = Box::pin(prepare_budget_audit_sibling(
            &mut service,
            &primary,
            &member,
            &store,
            &root.0.as_ref().unwrap().join("completion-audit.jsonl"),
        ))
        .await;
        (Some((effect, archive)), Some(sibling_member))
    } else {
        (None, None)
    };
    let mut independent_title = (!refuse_external_audit
        && matches!(
            mode,
            CompletionCase::NativeClaimBeforeRecross | CompletionCase::McpBeforeRecross
        ))
    .then(|| queue_independent_title(&mut service, &primary));
    let capacity_pane = (shell_conflict || retry_denial).then(|| {
        service
            .agent_scheduler_mut()
            .set_max_concurrent_agents(1)
            .unwrap();
        let pane = service
            .session_mut_for_tests()
            .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume(pane.as_str())
            .unwrap();
        service.set_pane_readiness(pane.as_str(), mez_agent::PaneReadinessState::Ready);
        service
            .execute_terminal_command(&primary, "select-pane -t %1")
            .unwrap();
        pane.to_string()
    });
    let turn = dispatch.turn.turn_id.clone();
    let denial_audit_path = root.0.as_ref().unwrap().join("denial-audit.jsonl");
    if project_denial {
        use crate::security::project::{ProjectTrustStore, TrustDecision};
        let path = root.0.as_ref().unwrap().canonicalize().unwrap();
        std::fs::create_dir_all(path.join(".git")).unwrap();
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(
                path.clone(),
                TrustDecision::Trusted,
                Some(path.join(".git")),
            )
            .unwrap();
        service.set_project_trust_store(trust, None);
    }
    if deny_audit_refused || project_denial {
        use crate::security::audit::{AuditConfig, AuditLog};
        let mut log = AuditLog::new(AuditConfig {
            enabled: true,
            path: denial_audit_path.clone(),
            hash_chain: false,
            required: true,
        });
        if deny_audit_refused {
            log.reject_next_applied_disapproval_for_tests();
        }
        service.set_audit_log(log);
    }
    let denial_archive = (retry_denial && !deny_audit_refused && !project_denial).then(|| {
        service
            .execute_agent_shell_command(&primary, "/log-level verbose")
            .unwrap();
        assert!(service.agent_verbose_enabled("%1"));
        service.fail_next_search_pane_denial_publication_for_tests();
        if !successful_search {
            service.defer_external_publication_until_pane_denial_for_tests(&turn);
        }
        (
            service.agent_transcript_store().unwrap().clone(),
            dispatch.turn.conversation_id.clone(),
        )
    });
    let audit_refusal_archive = refuse_external_audit.then(|| {
        (
            service.agent_transcript_store().unwrap().clone(),
            dispatch.turn.conversation_id.clone(),
            dispatch.turn.agent_id.clone(),
            dispatch.turn.pane_id.clone(),
        )
    });
    let external_archive = stop_mcp_before_handoff.then(|| {
        (
            service.agent_transcript_store().unwrap().clone(),
            dispatch.turn.conversation_id.clone(),
            dispatch.turn.agent_id.clone(),
            dispatch.turn.pane_id.clone(),
        )
    });
    let native_archive = (mode == CompletionCase::NativeClaimBeforeRecross && !pause_while_held)
        .then(|| {
            (
                service.agent_transcript_store().unwrap().clone(),
                dispatch.turn.conversation_id.clone(),
            )
        });
    let resolver_deadline = pane_bubblewrap.then(|| {
        let deadline = crate::runtime::current_unix_millis() + 9_000;
        service
            .agent_turn_ledger_mut()
            .set_turn_deadline(&turn, deadline)
            .unwrap();
        dispatch.turn.deadline_at_unix_millis = deadline;
        deadline
    });
    let agent = AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap();
    let external_count = mcp_fixture
        .as_ref()
        .map(|fixture| fixture.calls.clone())
        .unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
    let accepted_external_result = Arc::new(std::sync::Mutex::new(None));
    let external_listener = if external && !mcp && !search {
        Some(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap())
    } else {
        None
    };
    let external_url = external_listener
        .as_ref()
        .map(|listener| format!("http://{}/original", listener.local_addr().unwrap()));
    let expected_external_url = external_url.clone();
    let fetch_count = external_count.clone();
    let external_server = external_listener.map(|listener| tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            fetch_count.fetch_add(1, Ordering::SeqCst);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\noriginal").await.unwrap();
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id("local-chat")
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap()));
    dispatch.provider =
        crate::runtime::RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider);
    let sends = Arc::new(AtomicUsize::new(0));
    let count = sends.clone();
    let late_draining = mode == CompletionCase::LateDraining;
    let (wire_entered, wire_started) = tokio::sync::oneshot::channel();
    let (send_response, response_released) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0; 2048];
            let n = socket.read(&mut chunk).await.unwrap();
            assert_ne!(n, 0, "request closed before body");
            bytes.extend_from_slice(&chunk[..n]);
            if let Some(end) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:").map(str::trim))
                    .unwrap()
                    .parse()
                    .unwrap();
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
            assert!(bytes.len() < 1024 * 1024);
        }
        count.fetch_add(1, Ordering::SeqCst);
        if late_draining {
            wire_entered.send(()).unwrap();
            response_released.await.unwrap();
        }
        let content = if mcp {
            serde_json::json!({"rationale":"fixture", "actions":[{"type":"mcp_call","server":"fixture","tool":"echo","arguments":serde_json::json!({"message":"original"}).to_string()}]}).to_string()
        } else if search_with_pane {
            let mut actions = vec![
                serde_json::json!({"type":"web_search", "query":"original budget fixture"}),
                serde_json::json!({"type":"shell_command", "summary":"Original retained candidate", "command":command}),
            ];
            if retry_denial {
                actions.swap(0, 1);
                actions.push(serde_json::json!({"type":"shell_command", "summary":"Second pending pane command", "command":"printf second >> retained-candidate-count"}));
            }
            if !spawn_conflict && !shell_conflict && !retry_denial {
                actions.insert(1, serde_json::json!({"type":"issue_query", "limit":1}));
            }
            if local_failure {
                actions.insert(
                    1,
                    serde_json::json!({"type":"memory_search", "query":"fixture"}),
                );
            }
            if spawn_conflict {
                actions.insert(1, serde_json::json!({"type":"spawn_agent", "role":"worker", "task_prompt":"Inspect the fixture"}));
            }
            if shell_conflict {
                actions.insert(1, serde_json::json!({"type":"shell_command", "summary":"Allowed sibling", "command":"printf allowed-sibling"}));
            }
            serde_json::json!({"rationale":"fixture", "actions":actions}).to_string()
        } else if search {
            serde_json::json!({"rationale":"fixture", "actions":[{"type":"web_search", "query":"original budget fixture"}]}).to_string()
        } else if let Some(url) = external_url {
            serde_json::json!({"rationale":"fixture", "actions":[{"type":"fetch_url", "url":url}]})
                .to_string()
        } else if pane_patch_approval {
            serde_json::json!({"rationale":"fixture", "actions":[{"type":"apply_patch", "patch":"*** Begin Patch\n*** Add File: retained-candidate-count\n+x\n*** End Patch"}]}).to_string()
        } else if competing_slots {
            serde_json::json!({"rationale":"fixture", "actions":[
                {"type":"shell_command", "summary":"First pending command", "command":command},
                {"type":"shell_command", "summary":"Second pending command", "command":"printf second >> retained-candidate-count"}
            ]}).to_string()
        } else {
            serde_json::json!({"rationale":"fixture", "actions":[{"type":"shell_command", "summary":"Original retained candidate", "command":command}]}).to_string()
        };
        let body = serde_json::json!({"id":"original-completion", "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        // Observe any unexpected retry instead of disappearing after reply one.
        while let Ok((mut extra, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = extra.shutdown().await;
        }
    });
    if mode == CompletionCase::Release || late_draining {
        service.disable_agent_log_timestamps_for_tests();
    }
    let (handle, actor) = spawn_completion_actor(service);
    let drains = ProviderObservationDrains::default();
    let native_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let control = Box::pin(async {
        let mut native_workers = JoinSet::new();
        let mut native_owners = AgentProviderWorkerOwners::default();
        let mut fault_owner = None;
        let mut report = AsyncAgentProviderPollReport {
            polls: 0,
            executions: 0,
            idle_polls: 0,
            terminal_state: RuntimeLifecycleState::Running,
        };
        let mut worker = tokio::spawn(monitor_runtime_agent_provider_dispatch(
            handle.clone(),
            agent.clone(),
            turn.clone(),
            dispatch,
            drains.clone(),
        ));
        let mut joined = false;
        // Keep the large exercise frame behind the pointer before the unwind
        // adapter captures it. Cleanup still owns and polls the same exercise.
        let mut late_native_outcome = None;
        let mut late_external_key = None;
        // Construct and pin the ingress future in one small frame instead of
        // reserving an inline copy at each submission in the exercise.
        let submit = |batch| Box::pin(handle.submit_runtime_events(batch));
        let claim_native = |turn, action| Box::pin(handle.claim_native_shell_action(turn, action));
        let prepare_native =
            |turn, action| Box::pin(handle.prepare_budget_native_shell_claim(turn, action));
        let finish_native = |claim| Box::pin(handle.finish_budget_native_shell_claim(claim));
        let exercise = std::panic::AssertUnwindSafe(Box::pin(async {
            // Begin publication only after the original request issued. Keep
            // policy unavailable through the first park and its rendered hold.
            // The pre-settlement waits through the original monitor
            // settlement live in their own heap frame so the default test
            // stack does not reserve their combined size. They borrow the
            // monitor handle and consumption flag and return the settled
            // envelope after marking the handle consumed.
            let event = Box::pin(async {
            let pending_policy = if late_draining {
                Some(Box::pin(async {
                tokio::time::timeout(Duration::from_secs(5), wire_started).await.unwrap().unwrap();
                let writer = store.clone();
                let operation = tokio::task::spawn_blocking(move || {
                    let projection = writer.budget_policy_projection().unwrap();
                    let prior = projection.committed.unwrap();
                    let operation = BudgetPolicyPublication {
                        namespace: projection.namespace,
                        id: BudgetReceiptId::new("completion-late-draining").unwrap(),
                        expected_revision: projection.revision,
                        previous_digest: prior.digest,
                        proposed: BudgetConfigPolicy {
                            source: prior.source,
                            digest: "b".repeat(64),
                            limits: prior.limits,
                        },
                        supersedes: None,
                    };
                    writer.begin_budget_policy_publication(&operation).unwrap();
                    operation
                }).await.unwrap();
                send_response.send(()).unwrap();
                operation
                }).await)
            } else { None };
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if worker.is_finished() { return Err("completion escaped before equality hold".to_owned()); }
                    let parked = handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                        crate::runtime::RuntimeSideEffect::CancelTimer { key }
                        if key.kind == crate::runtime::RuntimeTimerKind::ProviderClaim && key.owner_id == turn && key.generation == 7
                    ));
                    if parked { return Ok(()); }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.map_err(|_| "completed original did not park".to_owned())??;
            if store.budget_account(&member.root).unwrap().known != (UsageTotals { input: 11, output: 3 }) {
                return Err("original expense not settled before completion hold".to_owned());
            }
            let expected_total = if let Some(sibling) = &sibling_member {
                assert_eq!(budget_receipts_for_root(&store, &member), 2);
                assert_eq!(budget_receipts_for_root(&store, sibling), 2);
                4
            } else {
                2
            };
            if rows(&store, "budget_receipts") != expected_total || !handle.agent_turn_is_running(&turn).await.unwrap() {
                return Err("original terminal receipt or claim missing".to_owned());
            }
            if let Some(operation) = pending_policy {
                Box::pin(async {
                waiting::assert_budget_notice_once(&handle).await;
                let writer = store.clone();
                tokio::task::spawn_blocking(move || {
                    writer.reconcile_budget_policy_publication(&operation, &operation.proposed.digest).unwrap();
                }).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !waiting::budget_notice_text(&handle).await.contains("session token budget draining") {
                        assert!(!worker.is_finished(), "parked result escaped before late draining");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.map_err(|_| "late exhaustion did not publish draining".to_owned())
                }).await?;
            }
            if mode == CompletionCase::Release || late_draining {
                for sample in 0..2 {
                    if sample != 0 {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    let text = waiting::budget_notice_text(&handle).await;
                    assert_eq!(text.matches("session token budget draining").count(), 1, "{text}");
                    assert!(text.contains("original provider result retained"), "{text}");
                    assert!(text.contains(member.root.as_str()), "{text}");
                    let notice = text.lines().map(|line| line.trim().trim_start_matches('│').trim()).collect::<Vec<_>>().join(" ");
                    assert!(notice.contains("known input 11/11, output 3/3"), "{text}");
                    assert_eq!(text.matches("session token budget hold").count(), usize::from(late_draining), "{text}");
                }
            }
            if mode == CompletionCase::Release {
                assert!(Box::pin(handle.refresh_completion_budget_activity(&turn)).await.unwrap());
                assert!(handle.sweep_parked_provider_budget_activity_for_tests(member.clone()).await.unwrap(),
                    "the original parked result must pin its root independently of membership");
            }
            if counter.exists() || handle.drain_runtime_side_effects(256).await.unwrap().iter().any(|effect| matches!(effect,
                crate::runtime::RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == &turn
            )) {
                return Err("candidate reached native action admission while completion held".to_owned());
            }
            if human {
                waiting::browser_input(&handle, &primary, b"/list-agents --all\r").await;
                waiting::browser_input(&handle, &primary, b"p").await;
                waiting::assert_browser_paused(&handle, "%1", true).await;
                if mode == CompletionCase::HumanFirst {
                    waiting::browser_input(&handle, &primary, b"p").await;
                    waiting::assert_browser_paused(&handle, "%1", false).await;
                }
            }
            // Clearing input alone cannot release the exhausted output side.
            super::remember_retirement::publish_policy(&store, "completion-insufficient", 'c', BudgetLimits {
                input: TokenLimit::Unlimited, output: TokenLimit::Limited(3),
            }).await;
            if tokio::time::timeout(Duration::from_millis(450), &mut worker).await.is_ok() {
                joined = true;
                return Err("insufficient raise published original candidate".to_owned());
            }
            let original = if read_failure {
                let db = rusqlite::Connection::open(store.path()).unwrap();
                let original: (String, String) = db.query_row(
                    "SELECT id,body FROM budget_receipts WHERE id=(SELECT retired_receipt FROM budget_admissions LIMIT 1)",
                    [], |row| Ok((row.get(0)?, row.get(1)?)),
                ).unwrap();
                db.execute("UPDATE budget_receipts SET body='{}' WHERE id=?1", [&original.0]).unwrap();
                Some(original)
            } else { None };
            if mode == CompletionCase::Stop { handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap(); }
            super::remember_retirement::publish_policy(&store, "completion-release", 'd', BudgetLimits::default()).await;
            if let Some(gate) = &resume_gate {
                tokio::time::timeout(Duration::from_secs(8), gate.0.notified()).await
                    .map_err(|_| "original completion did not reach adopted resume".to_owned())?;
                let timers = handle.drain_timer_side_effects(64).await.unwrap();
                if !timers.iter().any(|effect| matches!(effect,
                    crate::runtime::RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == crate::runtime::RuntimeTimerKind::ProviderClaim && key.owner_id == turn && key.generation == 7)) {
                    return Err("resume gate preceded actual original timer adoption".to_owned());
                }
                if mode == CompletionCase::StopAfterResume {
                    handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                    gate.1.notify_one();
                } else {
                    super::remember_retirement::publish_policy(&store, "completion-recross", 'e', BudgetLimits {
                        input: TokenLimit::Limited(11), output: TokenLimit::Limited(3),
                    }).await;
                    gate.1.notify_one();
                    tokio::time::timeout(Duration::from_secs(8), async {
                        loop {
                            if worker.is_finished() { return Err("recross escaped instead of reparking original".to_owned()); }
                            let parked = handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                                crate::runtime::RuntimeSideEffect::CancelTimer { key }
                                if key.kind == crate::runtime::RuntimeTimerKind::ProviderClaim && key.owner_id == turn && key.generation == 7));
                            if parked { return Ok(()); }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.map_err(|_| "recross did not park original after adopted timer".to_owned())??;
                    if !handle.agent_turn_is_running(&turn).await.unwrap() || counter.exists() {
                        return Err("recross lost original claim or executed candidate".to_owned());
                    }
                    super::remember_retirement::publish_policy(&store, "completion-second-release", 'f', BudgetLimits::default()).await;
                    tokio::time::timeout(Duration::from_secs(8), gate.0.notified()).await
                        .map_err(|_| "reparked original did not reacquire".to_owned())?;
                    gate.1.notify_one();
                }
            }
            if mode == CompletionCase::BudgetFirst {
                let early = tokio::time::timeout(Duration::from_millis(2300), &mut worker).await;
                joined |= early.is_ok();
                if early.is_ok() { return Err("budget lift cleared independent human Pause".to_owned()); }
                waiting::assert_browser_paused(&handle, "%1", true).await;
                waiting::browser_input(&handle, &primary, b"p").await;
                waiting::assert_browser_paused(&handle, "%1", false).await;
            }
            if let Some((id, body)) = original {
                let early = tokio::time::timeout(Duration::from_millis(2300), &mut worker).await;
                // A ready JoinHandle has already been consumed, even if the
                // following exact restoration fails and cleanup unwinds.
                joined |= early.is_ok();
                // Restore this fixture's exact before-image even if the
                // regression returned an early error/completion.
                rusqlite::Connection::open(store.path()).unwrap().execute(
                    "UPDATE budget_receipts SET body=?1 WHERE id=?2", [&body, &id],
                ).unwrap();
                if early.is_ok() {
                    return Err("read refusal discarded or published original response".to_owned());
                }
            }
            let event = tokio::time::timeout(Duration::from_secs(8), &mut worker).await
                .map_err(|_| "original completion did not settle after policy/Stop".to_owned())?;
            joined = true;
            let event = event
                .map_err(|error| error.to_string())?.map_err(|error| error.to_string())?;
            Ok(event)
            }).await?;
            // The adoption and mode-specific tail live in a second heap frame
            // for the same reason; the exercise frame only sequences the two
            // phases, and control keeps the monitor handle for its final join.
            Box::pin(async {
            if mode == CompletionCase::StopAfterResume {
                // Either the monitor notices Stop, or its authentic completed
                // envelope loses current adoption. Neither can offer an effect.
                if let Some((event, _)) = event {
                    let mut batch = RuntimeEventBatch::new();
                    batch.push(event);
                    if handle.submit_runtime_events(batch).await.map_err(|error| error.to_string())?.applied != 0 {
                        return Err("stopped resumed completion adopted".to_owned());
                    }
                }
                if handle.drain_runtime_side_effects(256).await.unwrap().iter().any(|effect| matches!(effect,
                    crate::runtime::RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == &turn)) {
                    return Err("Stop after timer adoption offered native candidate".to_owned());
                }
                return Ok(false);
            }
            let published = match &event {
                Some((RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled { completion, settlement }), _)) => {
                    use crate::storage::token_usage::budget::receipts::BudgetSettlementState;
                    let (first, released) = settlement.observations();
                    let expected_first = if late_draining {
                        BudgetSettlementState::PolicyUnavailable
                    } else {
                        BudgetSettlementState::Exhausted { input: true, output: true }
                    };
                    if first.state() != expected_first
                        || released.state() != BudgetSettlementState::WithinKnownLimits
                        || first.receipt != released.receipt
                        || released.known.input != 11 || released.known.output != 3
                        || released.revisions.projection <= first.revisions.projection {
                        return Err("original crossing/release observation was not delivered".to_owned());
                    }
                    matches!(completion.as_ref(), AgentProviderEvent::Completed { execution, .. }
                        if if mcp {
                            execution.response.action_batch.as_ref().is_some_and(|batch|
                                batch.actions.len() == 1 && matches!(&batch.actions[0].payload,
                                    mez_agent::AgentActionPayload::McpCall { server, tool, arguments_json }
                                        if server == "fixture" && tool == "echo" && serde_json::from_str::<serde_json::Value>(arguments_json).unwrap() == serde_json::json!({"message":"original"})))
                        } else if search {
                            execution.response.action_batch.as_ref().is_some_and(|batch|
                                batch.actions.len() == 1 && is_original_search(&batch.actions[0].payload))
                        } else if external {
                            execution.response.action_batch.as_ref().is_some_and(|batch|
                                batch.actions.len() == 1 && matches!(&batch.actions[0].payload,
                                    mez_agent::AgentActionPayload::FetchUrl { url, .. } if Some(url) == expected_external_url.as_ref()))
                        } else if pane_patch_approval {
                            execution.response.action_batch.as_ref().is_some_and(|batch|
                                batch.actions.len() == 1 && matches!(&batch.actions[0].payload,
                                    mez_agent::AgentActionPayload::ApplyPatch { patch, strip: None }
                                    if patch == "*** Begin Patch\n*** Add File: retained-candidate-count\n+x\n*** End Patch"))
                        } else { execution.response.action_batch.is_some() && execution.response.raw_text.contains("retained-native-candidate") })
                }
                _ => false,
            };
            if adopt {
                let (event, _) = event.ok_or_else(|| "original completion missing at adoption".to_owned())?;
                if mode == CompletionCase::PayloadRefusal {
                    for change in 0..4 {
                        let mut substituted = event.clone();
                        let RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled { completion, .. }) = &mut substituted else { unreachable!() };
                        let AgentProviderEvent::Completed { agent_id, turn_id, claim_generation, execution } = completion.as_mut() else { unreachable!() };
                        match change {
                            0 => execution.response.raw_text.push_str(" substituted"),
                            1 => execution.response.usage.output_tokens += 1000,
                            2 => *claim_generation += 1,
                            _ => {
                                let replacement = AgentProviderEvent::RoutingSelected {
                                    agent_id: agent_id.clone(), turn_id: turn_id.clone(), claim_generation: *claim_generation,
                                    selection: Box::new(mez_agent::AutoSizingRoutingSelection {
                                        selected_profile: mez_agent::ModelProfile {
                                            provider: execution.request.provider.clone(), model: execution.request.model.clone(),
                                            ..Default::default()
                                        },
                                        selected_profile_name: "substituted".into(), routing_token_usage_by_model: Default::default(),
                                        decision_summary: None, fallback: None,
                                    }),
                                };
                                **completion = replacement;
                            }
                        }
                        let mut invalid = RuntimeEventBatch::new();
                        invalid.push(substituted);
                        if handle.submit_runtime_events(invalid).await.is_ok() {
                            return Err("same-generation substituted settlement was accepted".to_owned());
                        }
                    }
                    if handle.drain_runtime_side_effects(256).await.unwrap().iter().any(|effect| matches!(effect,
                        crate::runtime::RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == &turn)) {
                        return Err("substituted settlement offered a native effect".to_owned());
                    }
                }
                if mode == CompletionCase::EnvelopeRefusal {
                    let RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled { settlement, .. }) = &event else {
                        return Err("original settlement envelope unavailable".to_owned());
                    };
                    // A real envelope is not authority to wrap another envelope.
                    // Rejection must precede mutation and leave the original
                    // claim able to adopt its exact result once afterward.
                    let mut malformed = RuntimeEventBatch::new();
                    let RuntimeEvent::AgentProvider(original) = event.clone() else { unreachable!() };
                    malformed.push(RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled {
                        completion: Box::new(original), settlement: settlement.clone(),
                    }));
                    if submit(malformed).await.is_ok() {
                        return Err("nested settlement was accepted".to_owned());
                    }
                    let premature = handle.drain_runtime_side_effects(256).await.unwrap();
                    if premature.iter().any(|effect| matches!(effect, crate::runtime::RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == &turn)) {
                        return Err("rejected settlement offered a native effect".to_owned());
                    }
                }
                if mode == CompletionCase::StopBeforeAdoption {
                    handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                    assert!(!handle.agent_turn_is_running(&turn).await.unwrap());
                    assert!(handle.sweep_parked_provider_budget_activity_for_tests(member.clone()).await.unwrap(),
                        "the original accounting owner must pin its root after Stop and before result ingress");
                }
                let mut batch = RuntimeEventBatch::new();
                batch.push(event.clone());
                let adopted = submit(batch).await.map_err(|error| error.to_string())?;
                let expected = mode != CompletionCase::StopBeforeAdoption;
                if (adopted.applied > 0) != expected { return Err("original Completed adoption disposition changed".to_owned()); }
                if !expected {
                    assert!(!handle.sweep_parked_provider_budget_activity_for_tests(member.clone()).await.unwrap(),
                        "late exact ingress must consume the original accounting owner without reviving the turn");
                }
                if let Some((instance, process)) = &pane {
                    if pane_patch_approval {
                        Box::pin(settle_external_fixture_bookkeeping(&handle)).await.map_err(|error| error.to_string())?;
                        Box::pin(assert_pane_patch_approval_stays_pending(&handle, &primary, instance, &turn)).await;
                        return Ok(published);
                    }
                    // Keep the pane-only approval and resolver checks out of
                    // the shared completion fixture's inline polling state.
                    return Box::pin(async {
                    if pane_approval {
                        Box::pin(settle_external_fixture_bookkeeping(&handle)).await.map_err(|error| error.to_string())?;
                        Box::pin(handle.refresh_held_provider_budget_activity()).await.unwrap();
                        assert!(Box::pin(handle.drain_pane_process_io_side_effects(instance.clone(), 64)).await.unwrap().is_empty());
                        if search_with_pane {
                            Box::pin(settle_search_before_pane_approval(&handle, &primary, &store, &turn, SearchPaneCase {
                                unavailable: unavailable_search,
                                success: successful_search,
                                spawn_conflict: spawn_conflict || shell_conflict,
                                capacity_pane: capacity_pane.as_deref(),
                                retry_denial,
                                deny_audit_refused,
                                denial_audit_path: project_denial.then_some(denial_audit_path.as_path()),
                                deny_project_write_failure,
                            })).await?;
                            let pane_effects = Box::pin(handle.drain_pane_process_io_side_effects(instance.clone(), 64)).await.unwrap();
                            for effect in pane_effects {
                                if let RuntimeSideEffect::PaneProcessIo {
                                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery }, ..
                                } = effect {
                                    assert!(retry_denial && delivery.delivery_id.is_none()
                                        && matches!(delivery.bytes.as_slice(), b"\x04" | b"exit\n"),
                                        "search settlement transferred input other than subshell exit");
                                }
                            }
                            if retry_denial {
                                if let Some((archive, conversation)) = denial_archive.as_ref() {
                                    Box::pin(wait_for_denial_archive(&handle, archive, conversation, &turn)).await?;
                                }
                                return Ok(published);
                            }
                            if unavailable_search {
                                Box::pin(assert_mixed_correction_results(&handle, agent.clone(), &turn, mode)).await;
                                return Ok(published);
                            }
                        }
                        if change_directory || competing_slots {
                            let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
                                id: crate::storage::token_usage::new_token_usage_event_id(),
                                namespace: member.namespace.clone(),
                                root: member.root.clone(),
                                input: Some(mez_agent::token_budget::BudgetOverride::Explicit(TokenLimit::Unlimited)),
                                output: None,
                            };
                            Box::pin(assert_pane_approval_refusal(&handle, &primary, instance, &turn,
                                changed_directory.as_deref().map(|directory| (directory, process.primary_pid())),
                                store.clone(), operation)).await;
                            return Ok(published);
                        }
                        let pending = Box::pin(pane_approval_control(&handle, &primary, "approval/list", serde_json::json!({"state":"pending"}))).await;
                        assert!(pending.get("error").is_none(), "{pending}");
                        let [request] = pending["result"]["approvals"].as_array().expect("approval list envelope").as_slice() else {
                            panic!("expected one pending shell approval: {pending}");
                        };
                        assert_eq!(request["action_kind"], "shell_command");
                        if replace_approval {
                            Box::pin(handle.replace_budget_readiness_command_for_tests(&turn, "printf replacement".into())).await.unwrap();
                        }
                        let decision = if mode == CompletionCase::PaneApproval {
                            Box::pin(resolve_cold_pane_approval_by_policy(&handle, &primary)).await;
                            None
                        } else {
                            Some(Box::pin(pane_approval_control(&handle, &primary, "approval/decide", serde_json::json!({
                                "approval_id":request["id"], "decision":"approve", "idempotency_key":"budget-pane-approval"
                            }))).await)
                        };
                        if replace_approval {
                            let decision = decision.expect("explicit stale decision was attempted");
                            Box::pin(handle.refresh_held_provider_budget_activity()).await.unwrap();
                            assert!(Box::pin(handle.drain_pane_process_io_side_effects(instance.clone(), 64)).await.unwrap().is_empty());
                            assert!(!Box::pin(handle.drain_timer_side_effects(64)).await.unwrap().iter().any(|effect| matches!(effect,
                                RuntimeSideEffect::ScheduleTimer { key, .. }
                                    if key.kind == crate::runtime::RuntimeTimerKind::ReadinessProbe
                            )));
                            assert!(decision["error"]["message"].as_str().is_some_and(|message| message.contains("original proposal or mode")), "{decision}");
                            return Ok(published);
                        }
                        if let Some(decision) = decision {
                            assert!(decision.get("error").is_none(), "{decision}");
                        }
                    }
                    let effects = handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap();
                    if effects.iter().any(|effect| matches!(effect,
                        crate::runtime::RuntimeSideEffect::PaneProcessIo {
                            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { .. }, ..
                        })) {
                        return Err("policy lift authorized a pane wrapper or preparation write".to_owned());
                    }
                    if !handle.agent_turn_is_running(&turn).await.unwrap() {
                        return Err("pane containment terminalized the original turn".to_owned());
                    }
                    let RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled { completion, .. }) = &event else {
                        return Err("original settled pane response missing".to_owned());
                    };
                    let AgentProviderEvent::Completed { execution, .. } = completion.as_ref() else {
                        return Err("original pane execution missing".to_owned());
                    };
                    if !handle.retains_pane_action_for_tests(turn.clone(), instance.pane_id.clone(), execution.clone()).await.unwrap() {
                        return Err("original pane action was not retained unissued".to_owned());
                    }
                    let mut duplicate = RuntimeEventBatch::new();
                    duplicate.push(event);
                    if submit(duplicate).await.unwrap().applied != 0 {
                        return Err("duplicate Completed reapplied retained pane response".to_owned());
                    }
                    if handle.drain_runtime_side_effects(256).await.unwrap().iter().any(|effect| matches!(effect,
                        crate::runtime::RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == &turn
                    )) {
                        return Err("original pane action was offered to the native executor".to_owned());
                    }
                    let set_input = |limit| {
                        let store = store.clone();
                        let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
                            id: crate::storage::token_usage::new_token_usage_event_id(),
                            namespace: member.namespace.clone(),
                            root: member.root.clone(),
                            input: Some(mez_agent::token_budget::BudgetOverride::Explicit(limit)),
                            output: None,
                        };
                        tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
                    };
                    // Lower the durable ledger without notifying the actor: its
                    // cached permissive view must not authorize an actual write.
                    if resolver_hook {
                        handle.refresh_held_provider_budget_activity().await.unwrap();
                        assert!(handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap().is_empty(),
                            "resolver wrote before the configured pre-shell gate passed");
                        assert!(!handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                            RuntimeSideEffect::ScheduleTimer { key, .. }
                                if key.kind == crate::runtime::RuntimeTimerKind::PathResolution
                        )));
                        assert_eq!(handle.pane_certification_snapshot("%1").await.unwrap().running_shell_transactions, 0);
                        return Ok(published);
                    }
                    set_input(TokenLimit::Limited(11)).await.unwrap().unwrap();
                    handle.refresh_held_provider_budget_activity().await.unwrap();
                    let refused = handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap();
                    assert!(refused.is_empty(), "writer refusal transferred a probe");
                    if ready_approval {
                        Box::pin(handle.refresh_completion_budget_activity(&turn)).await.unwrap();
                    }
                    assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&turn).await.unwrap());

                    set_input(TokenLimit::Unlimited).await.unwrap().unwrap();
                    if change_shell_mode {
                        Box::pin(assert_pane_approval_refuses_native_redispatch(&handle, &primary, instance, &turn)).await;
                        return Ok(published);
                    }
                    if detach_decider {
                        return Box::pin(async {
                            let mut batch = RuntimeEventBatch::new();
                            batch.push(RuntimeEvent::Client(crate::runtime::ClientEvent::Disconnected {
                                client_id: primary.clone(),
                                reason: "approval fixture disconnect".into(),
                            }));
                            assert_eq!(submit(batch).await.unwrap().applied, 1);
                            Box::pin(handle.refresh_completion_budget_activity(&turn)).await.unwrap();
                            assert!(handle.budget_capability_lift_evidence_for_tests(&turn).await.unwrap().0);
                            assert!(handle.agent_turn_is_running(&turn).await.unwrap());
                            for _ in 0..2 {
                                handle.refresh_held_provider_budget_activity().await.unwrap();
                            }
                            assert!(handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap().is_empty());
                            assert!(!handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                                    if key.kind == crate::runtime::RuntimeTimerKind::BudgetPaneWorkload
                            )));
                            Ok(published)
                        }).await;
                    }
                    if ready_approval {
                        let marker = Box::pin(assert_approved_ready_pane_transfer(&handle, instance, &turn)).await;
                        if search_with_pane {
                            Box::pin(assert_mixed_pane_correction(&handle, instance, agent.clone(), &turn, marker, mode)).await;
                        }
                        return Ok(published);
                    }
                    handle.finish_changed_budget_readiness_action_for_tests(&turn).await.unwrap();
                    assert!(handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap().is_empty(),
                        "a probe grant must not transfer for a same-ID replacement command");
                    let active_resolver_deadline = if let Some(before_provider_hold) = resolver_deadline {
                        let active = handle.budget_turn_deadline_for_tests(&turn).await.unwrap().unwrap();
                        assert!(active >= before_provider_hold);
                        Some(active)
                    } else {
                        None
                    };
                    handle.fill_budget_readiness_timer_lane_for_tests().await.unwrap();
                    handle.refresh_held_provider_budget_activity().await.unwrap();
                    assert!(handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap().is_empty());
                    // A real drain makes space for the registered deadline and
                    // the original input; no claim replay or unrelated event.
                    let mut timers = handle.drain_timer_side_effects(4096).await.unwrap();
                    timers.extend(handle.drain_timer_side_effects(4096).await.unwrap());
                    if pane_capability {
                        assert!(Box::pin(handle.drain_pane_io_side_effects(instance.pane_id.clone(), 64))
                            .await.unwrap().iter().all(|effect| !matches!(effect,
                                RuntimeSideEffect::WritePaneShellInput { .. }
                                | RuntimeSideEffect::PaneProcessIo {
                                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { .. }, ..
                                }
                            )), "a pane-only worker must not consume generation-bound shell input");
                    }
                    let issued = handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap();
                    let markers: Vec<_> = issued.iter().filter_map(|effect| match effect {
                        RuntimeSideEffect::PaneProcessIo {
                            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery }, ..
                        } => delivery.delivery_id.as_deref(),
                        _ => None,
                    }).collect();
                    let [marker] = markers.as_slice() else {
                        panic!("expected one generated prerequisite write, got {markers:?}");
                    };
                    // The pane drain consumes lease controls rather than returning them.
                    let (timer_kind, readiness) = if pane_capability {
                        (crate::runtime::RuntimeTimerKind::BudgetBubblewrapCapabilityProbe, mez_agent::PaneReadinessState::Busy)
                    } else if pane_resolution {
                        (crate::runtime::RuntimeTimerKind::PathResolution, mez_agent::PaneReadinessState::Busy)
                    } else {
                        (crate::runtime::RuntimeTimerKind::ReadinessProbe, mez_agent::PaneReadinessState::Probing)
                    };
                    let matching_timers: Vec<_> = timers.iter().filter_map(|effect| match effect {
                        RuntimeSideEffect::ScheduleTimer { key, .. }
                            if key.kind == timer_kind && key.owner_id == *marker => Some(key),
                        _ => None,
                    }).collect();
                    let [timer] = matching_timers.as_slice() else {
                        panic!("prerequisite deadline must refill exactly once: {matching_timers:?}");
                    };
                    let snapshot = handle.pane_certification_snapshot("%1").await.unwrap();
                    assert_eq!(snapshot.readiness, readiness);
                    assert_eq!(snapshot.running_shell_transactions, 1);
                    if pane_capability {
                        Box::pin(async {
                            assert!(issued.iter().any(|effect| matches!(effect,
                                RuntimeSideEffect::PaneProcessIo {
                                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery }, ..
                                } if delivery.write_failure_marker() == Some(*marker)
                            )), "the actor must hand the worker the original failure marker");
                            let mut failed = RuntimeEventBatch::new();
                            failed.push(RuntimeEvent::PaneProcess {
                                instance: instance.clone(),
                                event: crate::runtime::PaneProcessEvent::ShellTransactionWriteFailed {
                                    marker: format!("retired-{marker}"),
                                    error: "fixture delayed write failure".into(),
                                },
                            });
                            let report = submit(failed).await.unwrap();
                            assert_eq!((report.accepted, report.applied), (1, 0));
                            let mut unmarked = RuntimeEventBatch::new();
                            unmarked.push(RuntimeEvent::PaneProcess {
                                instance: instance.clone(),
                                event: crate::runtime::PaneProcessEvent::Pane(crate::runtime::PaneEvent::WriteFailed {
                                    pane_id: instance.pane_id.clone(),
                                    error: "fixture ordinary input failure".into(),
                                }),
                            });
                            let report = submit(unmarked).await.unwrap();
                            assert_eq!((report.accepted, report.applied), (1, 1), "ordinary diagnostics still apply");
                            let still_live = handle.pane_certification_snapshot("%1").await.unwrap();
                            assert_eq!(still_live.readiness, readiness);
                            assert_eq!(still_live.running_shell_transactions, 1);
                            assert!(handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap().is_empty());
                            // The joined read adopts the durable crossing, but is not a grant.
                            set_input(TokenLimit::Limited(11)).await.unwrap().unwrap();
                            assert!(Box::pin(handle.reconcile_budget_activity(&turn)).await.unwrap());
                            assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&turn).await.unwrap());
                            assert!(handle.agent_turn_is_running(&turn).await.unwrap());
                            let held = handle.pane_certification_snapshot("%1").await.unwrap();
                            assert_eq!(held.readiness, readiness);
                            assert_eq!(held.running_shell_transactions, 1);
                        }).await;
                    }
                    handle.refresh_held_provider_budget_activity().await.unwrap();
                    assert!(handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap().is_empty());
                    if let Some(deadline) = active_resolver_deadline {
                        assert_eq!(handle.budget_turn_deadline_for_tests(&turn).await.unwrap(), Some(deadline));
                        for (now_ms, remaining) in [(deadline - 1, 1), (deadline, 0)] {
                            let mut events = RuntimeEventBatch::new();
                            events.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                                key: (*timer).clone(), now_ms,
                            }));
                            handle.submit_runtime_events(events).await.unwrap();
                            assert_eq!(handle.pane_certification_snapshot("%1").await.unwrap().running_shell_transactions, remaining);
                            if pane_capability && remaining == 1 {
                                Box::pin(async {
                                    let rearmed = handle.drain_timer_side_effects(4096).await.unwrap();
                                    let keys = rearmed.iter().filter_map(|effect| match effect {
                                        RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == timer_kind => Some(key),
                                        _ => None,
                                    }).collect::<Vec<_>>();
                                    assert_eq!(keys, vec![*timer], "recross must preserve the original probe timer key");
                                }).await;
                            }
                        }
                        if pane_capability {
                            assert!(!handle.agent_turn_is_running(&turn).await.unwrap(),
                                "expired staged capability must retain failure and fence its original action");
                            Box::pin(async {
                                let compatibility = handle.drain_pane_io_side_effects(instance.pane_id.clone(), 64).await.unwrap();
                                assert!(!compatibility.iter().any(|effect| matches!(effect,
                                    RuntimeSideEffect::PaneProcessIo {
                                        effect: crate::runtime::PaneProcessIoEffect::CancelShellInput { delivery_id, .. }, ..
                                    } if delivery_id == *marker
                                )), "the compatibility worker must not take the exact cancellation");
                                let exact = handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap();
                                let cancellations = exact.iter().filter_map(|effect| match effect {
                                    RuntimeSideEffect::PaneProcessIo {
                                        instance: target,
                                        effect: crate::runtime::PaneProcessIoEffect::CancelShellInput { delivery_id, exact_process },
                                    } => Some((target, delivery_id.as_str(), *exact_process)),
                                    _ => None,
                                }).collect::<Vec<_>>();
                                assert_eq!(cancellations, vec![(instance, *marker, true)]);
                                set_input(TokenLimit::Unlimited).await.unwrap().unwrap();
                                assert!(Box::pin(handle.reconcile_budget_activity(&turn)).await.unwrap());
                                assert_eq!(handle.budget_capability_lift_evidence_for_tests(&turn).await.unwrap(), (true, true),
                                    "lift must be observed and the original probe timeout refusal retained");
                                assert!(!handle.agent_turn_is_running(&turn).await.unwrap(),
                                    "lifting the numeric hold must not reopen the failed probe's action");
                            }).await;
                        }
                        handle.refresh_held_provider_budget_activity().await.unwrap();
                        let effects = handle.drain_pane_process_io_side_effects(instance.clone(), 64).await.unwrap();
                        assert!(!effects.iter().any(|effect| matches!(effect, RuntimeSideEffect::PaneProcessIo {
                            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { .. }, ..
                        })), "probe expiry must not replay input or dispatch the payload");
                    }
                    assert!(handle.drain_agent_provider_dispatch_side_effects(64).await.unwrap().is_empty());
                    Ok(published)
                    }).await;
                }
                let effects = handle.drain_runtime_side_effects(256).await.unwrap();
                if mode == CompletionCase::NativeClaimBeforeRecross
                    && effects.iter().any(|effect| matches!(effect, RuntimeSideEffect::RunProgramHook { .. }))
                {
                    return Err("unclaimed native shell offer admitted an executable pre-shell hook".to_owned());
                }
                if search && effects.iter().any(|effect| matches!(effect,
                    RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. } if turn_id == &turn))
                {
                    return Err("web search offered work to the native shell worker".to_owned());
                }
                let offers = effects.into_iter().filter_map(|effect| match effect {
                    crate::runtime::RuntimeSideEffect::DispatchNativeShellAction { turn_id, action_id } if turn_id == turn => Some(action_id),
                    crate::runtime::RuntimeSideEffect::DispatchApprovedExternalAction { turn_id, action_id } if external && turn_id == turn => Some(action_id),
                    _ => None,
                }).collect::<Vec<_>>();
                if offers.len() != usize::from(expected) { return Err(format!("native candidate offers: expected {expected}, got {}", offers.len())); }
                if let Some(action) = offers.first() {
                    if external {
                        // Keep external-only settlement state out of the shared
                        // adoption frame when the native fixture is polled.
                        return Box::pin(async {
                        if search {
                            Box::pin(qualify_search_claim(&handle, &store, &turn, action)).await?;
                            return Ok(published);
                        }
                        if mode == CompletionCase::McpPostFence {
                            super::remember_retirement::publish_policy(&store, "post-mcp-offer", 'e', BudgetLimits {
                                input: TokenLimit::Limited(11), output: TokenLimit::Limited(3),
                            }).await;
                            let refused = handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_none();
                            let (transport_owned, _) = handle.budget_mcp_schema_probe_for_tests(turn.clone(), action.clone(), "fixture".into(), false).await.unwrap();
                            if !refused || !transport_owned || external_count.load(Ordering::SeqCst) != 0 {
                                return Err("post-fence MCP offer leased or executed transport".to_owned());
                            }
                            return Ok(published);
                        }
                        if matches!(mode, CompletionCase::ExternalWriterContention | CompletionCase::McpWriterContention) {
                            let writer = rusqlite::Connection::open(store.path()).unwrap();
                            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
                            let refused = handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_none();
                            writer.execute_batch("ROLLBACK").unwrap();
                            drop(writer);
                            if !refused { return Err("external claim bypassed the original accounting/policy writer".to_owned()); }
                        }
                        let preclaimed = if !matches!(mode, CompletionCase::ExternalWriterContention | CompletionCase::McpWriterContention) {
                            let crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(mut work) = handle.prepare_budget_external_claim(turn.clone(), action.clone()).await.unwrap() else {
                                return Err("original external offer did not prepare".to_owned());
                            };
                            if mode == CompletionCase::ExternalCaptureDrop {
                                drop(work);
                                None
                            } else {
                                let claim = if mode == CompletionCase::ExternalObserverDrop {
                                    let (entered, release) = work.gate_native_writer_for_tests();
                                    let mut writer = tokio::task::spawn_blocking(move || work.execute());
                                    tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.unwrap();
                                    let mut observer = Box::pin(async { (&mut writer).await });
                                    let pending = observer.as_mut().now_or_never().is_none();
                                    drop(observer);
                                    let coalesced = matches!(handle.prepare_budget_external_claim(turn.clone(), action.clone()).await.unwrap(), crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused);
                                    release.send(()).unwrap();
                                    let claim = writer.await.unwrap();
                                    if !pending || !coalesced { return Err("cancelled external observer released active writer custody".to_owned()); }
                                    claim
                                } else { tokio::task::spawn_blocking(move || work.execute()).await.unwrap() };
                                if !matches!(handle.prepare_budget_external_claim(turn.clone(), action.clone()).await.unwrap(), crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused) {
                                    return Err("duplicate external preparation borrowed the original claim".to_owned());
                                }
                                if mode == CompletionCase::McpSchemaDrift {
                                    let (owned_before, _) = handle.budget_mcp_schema_probe_for_tests(turn.clone(), action.clone(), "fixture".into(), true).await.unwrap();
                                    let refused = handle.finish_budget_external_claim(claim).await.unwrap().is_none();
                                    let (owned_after, schema_failure) = handle.budget_mcp_schema_probe_for_tests(turn.clone(), action.clone(), "fixture".into(), false).await.unwrap();
                                    if !owned_before || !owned_after || !refused || external_count.load(Ordering::SeqCst) != 0
                                        || !schema_failure {
                                        return Err("changed MCP schema lost original transport or exact failure evidence".to_owned());
                                    }
                                    return Ok(published);
                                }
                                if mode == CompletionCase::ExternalClaimDrop {
                                    drop(claim);
                                    None
                                } else if mode == CompletionCase::ExternalClaimClosedReply {
                                    use crate::host::async_runtime::{AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope};
                                    let (reply, receiver) = tokio::sync::oneshot::channel();
                                    drop(receiver);
                                    handle.sender.send(AsyncRuntimeRequestEnvelope::new(
                                        AsyncRuntimeRequest::FinishBudgetExternalClaim { claim, reply },
                                    )).await.unwrap();
                                    None
                                } else if matches!(mode, CompletionCase::ExternalPause | CompletionCase::ExternalStop | CompletionCase::McpStop) {
                                    if mode == CompletionCase::ExternalPause {
                                        waiting::browser_input(&handle, &primary, b"/list-agents --all\r").await;
                                        waiting::browser_input(&handle, &primary, b"p").await;
                                        waiting::assert_browser_paused(&handle, "%1", true).await;
                                    } else { handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap(); }
                                    if handle.finish_budget_external_claim(claim).await.unwrap().is_some() || external_count.load(Ordering::SeqCst) != 0 {
                                        return Err("paused/stopped original external claim revived".to_owned());
                                    }
                                    if mode == CompletionCase::ExternalPause {
                                        waiting::browser_input(&handle, &primary, b"p").await;
                                        waiting::assert_browser_paused(&handle, "%1", false).await;
                                        if handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_some() {
                                            return Err("Resume revived a superseded approval allocation".to_owned());
                                        }
                                    }
                                    return Ok(published);
                                } else {
                                    if mode == CompletionCase::McpBeforeRecross {
                                        Box::pin(async {
                                            let store = store.clone();
                                            let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
                                                id: "post-mcp-claim-root-a".into(),
                                                namespace: member.namespace.clone(),
                                                root: member.root.clone(),
                                                input: Some(mez_agent::token_budget::BudgetOverride::Explicit(TokenLimit::Limited(0))),
                                                output: Some(mez_agent::token_budget::BudgetOverride::Explicit(TokenLimit::Limited(0))),
                                            };
                                            tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation)).await.unwrap().unwrap();
                                        }).await;
                                    } else if mode == CompletionCase::ExternalBeforeRecross {
                                        super::remember_retirement::publish_policy(&store, "post-external-claim", 'e', BudgetLimits {
                                            input: TokenLimit::Limited(0), output: TokenLimit::Limited(0),
                                        }).await;
                                    }
                                    Some(handle.finish_budget_external_claim(claim).await.unwrap()
                                        .ok_or_else(|| "writer-claimed original external offer did not transfer".to_owned())?)
                                }
                            }
                        } else { None };
                        let mut dispatch = if let Some(dispatch) = preclaimed { dispatch } else {
                            handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap()
                                .ok_or_else(|| "original external offer did not recover".to_owned())?
                        };
                        if mode == CompletionCase::ExternalDispatchAbandoned {
                            assert!(dispatch.mcp.is_none() && dispatch.budget_custody.is_some());
                            late_external_key = Some((turn.clone(), action.clone(), dispatch.attempt.clone()));
                            drop(dispatch);
                            handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                            assert!(handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_none());
                            return Ok(published);
                        }
                        if mode == CompletionCase::ExternalDispatchAbandonedAfterStop {
                            assert!(dispatch.mcp.is_none() && dispatch.budget_custody.is_some());
                            let attempt = (turn.clone(), action.clone(), dispatch.attempt.clone());
                            let root = (member.namespace.as_str().to_owned(), member.root.as_str().to_owned());
                            late_external_key = Some(attempt.clone());
                            handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                            let observe = || handle.detached_external_receipt_for_tests(attempt.clone(), root.clone());
                            let fire_idle_cleanup = async || {
                                let key = handle.drain_timer_side_effects(128).await.unwrap().into_iter()
                                    .find_map(|effect| match effect {
                                        RuntimeSideEffect::ScheduleTimer { key, .. }
                                            if key.kind == crate::runtime::RuntimeTimerKind::IdleCleanup => Some(key),
                                        _ => None,
                                    }).expect("the held handoff must keep idle cleanup scheduled");
                                let mut events = RuntimeEventBatch::new();
                                events.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                                    key,
                                    now_ms: crate::runtime::current_unix_millis(),
                                }));
                                handle.submit_runtime_events(events).await.unwrap()
                            };
                            assert_eq!(observe().await.unwrap(), Some((false, false)));
                            Box::pin(fire_idle_cleanup()).await;
                            assert_eq!(observe().await.unwrap(), Some((false, false)));
                            drop(dispatch);
                            assert_eq!(observe().await.unwrap(), Some((false, false)));
                            assert_eq!(Box::pin(fire_idle_cleanup()).await.applied, 1);
                            assert_eq!(observe().await.unwrap(), None);
                            assert!(handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_none());
                            return Ok(published);
                        }
                        let handoff_gate = (stop_mcp_before_handoff || refuse_external_audit).then(|| Arc::new((
                            tokio::sync::Notify::new(), tokio::sync::Notify::new(),
                        )));
                        dispatch.result_handoff_gate_for_tests = handoff_gate.clone();
                        dispatch.accepted_result_for_tests = Some(accepted_external_result.clone());
                        if stdio_signal_failure {
                            let Some(crate::runtime::RuntimeMcpTransport::Stdio(connection)) =
                                &mut dispatch.mcp.as_mut().unwrap().transport
                            else {
                                panic!("signal refusal must use the original stdio lease");
                            };
                            connection.refuse_retirement_signal_for_tests(libc::EPERM);
                        }
                        let late_key = (turn.clone(), action.clone(), dispatch.attempt.clone());
                        let custody = dispatch.budget_custody.clone();
                        let seeded = if refuse_external_audit {
                            assert!(custody.is_some());
                            assert_eq!(dispatch.mcp.is_some(), refuse_mcp_audit);
                            Some(Box::pin(seed_external_worker_for_tests(&handle, dispatch)).await)
                        } else {
                            worker_ownership::spawn_owned_external_agent_worker(
                                &mut native_workers, &mut native_owners, handle.clone(), dispatch,
                            );
                            None
                        };
                        if stdio_mcp && stop_mcp_before_response {
                            let calls = counter.with_file_name("stdio-calls");
                            Box::pin(async {
                                tokio::time::timeout(Duration::from_secs(2), async {
                                    while !std::fs::read(&calls).is_ok_and(|bytes| bytes == b"call") {
                                        tokio::time::sleep(Duration::from_millis(5)).await;
                                    }
                                }).await.expect("the exact stdio request never reached the fixture");
                                assert!(accepted_external_result.lock().unwrap().is_none());
                                handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                                handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                                settle_independent_title(&handle, &drains, &member, independent_title.take().unwrap()).await;
                            }).await;
                        }
                        if let Some((received, release)) = mcp_response_gate.as_deref() {
                            Box::pin(async {
                                tokio::time::timeout(Duration::from_secs(5), received.notified())
                                    .await.expect("original MCP request did not reach fixture");
                                for _ in 0..2 {
                                    assert!(handle.refresh_completion_budget_activity(&turn).await.unwrap());
                                    let text = waiting::budget_notice_text(&handle).await;
                                    // A narrow split may wrap even inside the root ID.
                                    let notice: String = text.chars().filter(|c| !c.is_whitespace() && *c != '│').collect();
                                    let expected = format!("sessiontokenbudgetdraining;root{};originalexternalactionsettlementpending", member.root.as_str());
                                    assert_eq!(notice.matches(&expected).count(), 1, "{text}");
                                }
                                assert!(accepted_external_result.lock().unwrap().is_none());
                                if !stop_mcp_before_handoff {
                                    if stop_mcp_before_response {
                                        handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                                    }
                                    handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                                    if let Some(title) = independent_title.take() {
                                        Box::pin(settle_independent_title(&handle, &drains, &member, title)).await;
                                    }
                                }
                            }).await;
                            if !stop_mcp_before_response {
                                release.notify_one();
                            }
                        }
                        if let Some(gate) = handoff_gate {
                            Box::pin(async {
                                tokio::time::timeout(Duration::from_secs(5), gate.0.notified())
                                    .await.expect("physical external result did not reach handoff");
                                assert!(accepted_external_result.lock().unwrap().is_none());
                                if let Some((path, revoked, snapshots)) = &audit_reload {
                                    std::fs::write(path, revoked).unwrap();
                                    let reload = handle.handle_control_input_for_connection_with_snapshots(
                                        crate::control::encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"budget-mcp-audit-refusal"}}"#),
                                        4096,
                                        crate::control::ControlConnectionState::trusted_existing_client(primary.clone()),
                                        crate::storage::snapshot::SnapshotRepository::new(snapshots.clone()),
                                    ).await.unwrap();
                                    let (body, _) = crate::control::decode_control_frame(&reload.output, 4096).unwrap();
                                    assert!(body.contains("audit logging is required but disabled") || body.contains(r#""operation":"reload""#), "{body}");
                                    assert!(handle.agent_turn_is_running(&turn).await.unwrap());
                                    return;
                                }
                                let mut foreign = late_key.clone();
                                foreign.2.push_str("-foreign");
                                assert!(!handle.complete_joined_budget_external_action(foreign, custody.clone().unwrap()).await.unwrap());
                                assert!(!handle.complete_joined_budget_external_action(late_key.clone(), custody.clone().unwrap()).await.unwrap());
                                assert!(matches!(handle.complete_approved_external_action(crate::runtime::RuntimeApprovedExternalActionOutcome {
                                    turn_id: late_key.0.clone(),
                                    action_id: late_key.1.clone(),
                                    attempt: late_key.2.clone(),
                                    result: Err(MezError::invalid_state("substituted external outcome")),
                                    mcp_transport: None,
                                }).await.unwrap(), crate::host::async_runtime::actor_types::ExternalActionCompletion::Applied(false)));
                                handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                                handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                                if !stdio_signal_failure && !archive_before_stdio {
                                    Box::pin(settle_independent_title(&handle, &drains, &member, independent_title.take().unwrap())).await;
                                }
                                if refuse_external_archive {
                                    // Drain Stop's own archive before faulting the late append.
                                    Box::pin(settle_external_fixture_bookkeeping(&handle)).await.unwrap();
                                    external_archive.as_ref().unwrap().0.fail_transcript_append_attempts(u8::MAX);
                                }
                            }).await;
                            gate.1.notify_one();
                        }
                        if let Some(seed) = seeded {
                            Box::pin(reap_seeded_external_worker_for_tests(
                                &handle, std::future::ready(seed), sibling,
                            )).await.map_err(|error| error.to_string())?;
                            assert!(accepted_external_result.lock().unwrap().is_none(), "refusal is not acceptance");
                            let (state, ownership) = handle.provider_turn_state_and_ownership_for_tests(&turn).await.unwrap();
                            assert!(state.is_some(), "the original turn must still be observable before Stop");
                            assert_eq!(ownership, (false, false), "refusal must not queue or claim a continuation even under budget hold");
                            assert!(!handle.complete_joined_budget_external_action(late_key.clone(), custody.unwrap()).await.unwrap(), "duplicate delivery cannot qualify again");
                            assert!(handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_none());
                            assert_eq!(handle.lifecycle_state().await.unwrap(), RuntimeLifecycleState::Running);
                            late_external_key = Some(late_key);
                            return Ok(published);
                        }
                        let result = tokio::time::timeout(Duration::from_secs(8), native_workers.join_next_with_id()).await
                            .map_err(|_| "original external monitor did not finish".to_owned())?.unwrap();
                        if archive_before_stdio {
                            let custody = custody.as_ref().unwrap();
                            let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
                            custody.gate_stdio_retirement_for_tests(gate.clone());
                            let root = (member.namespace.as_str().to_owned(), member.root.as_str().to_owned());
                            let delivery = record_owned_agent_provider_worker(result, &handle, &mut report, &mut native_owners, &drains);
                            let archive = async {
                                let observation = async {
                                    tokio::time::timeout(Duration::from_secs(5), gate.0.notified()).await.unwrap();
                                    assert!(!custody.has_clean_detached_stdio_retirement());
                                    settle_external_fixture_bookkeeping(&handle).await.unwrap();
                                    let (store, conversation, _, _) = external_archive.as_ref().unwrap();
                                    let rows = store.inspect(conversation).unwrap();
                                    assert_eq!(rows.iter().filter(|row| row.turn_id == late_key.0 && row.content.strip_prefix("[late external action result after interruption/v1]").is_some_and(|content| content.contains(&late_key.2))).count(), 1);
                                    assert_eq!(handle.detached_external_receipt_for_tests(late_key.clone(), root.clone()).await.unwrap(), Some((false, true)), "the original ACK cannot substitute for local cleanup");
                                    assert!(!custody.has_clean_detached_stdio_retirement());
                                    assert!(handle.refresh_completion_budget_activity(&turn).await.unwrap());
                                    assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&turn).await.unwrap());
                                    handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                                    Box::pin(settle_independent_title(&handle, &drains, &member, independent_title.take().unwrap())).await;
                                    assert_eq!(handle.detached_external_receipt_for_tests(late_key.clone(), root.clone()).await.unwrap(), Some((false, true)), "independent progress must not release the original receipt");
                                    assert!(!custody.has_clean_detached_stdio_retirement());
                                };
                                let observation = std::panic::AssertUnwindSafe(observation).catch_unwind().await;
                                gate.1.notify_one();
                                observation
                            };
                            let (delivery, observation) = tokio::join!(Box::pin(delivery), Box::pin(archive));
                            delivery.map_err(|error| error.to_string())?;
                            if let Err(panic) = observation {
                                std::panic::resume_unwind(panic);
                            }
                            assert!(custody.has_clean_detached_stdio_retirement());
                            assert_eq!(handle.detached_external_receipt_for_tests(late_key.clone(), root).await.unwrap(), None);
                        } else {
                            record_owned_agent_provider_worker(result, &handle, &mut report, &mut native_owners, &drains).await.map_err(|error| error.to_string())?;
                        }
                        if stdio_mcp && !archive_before_stdio {
                            let custody = custody.as_ref().unwrap();
                            assert!(!custody.detached_stdio_observation_pending(), "exact stdio reader joins and child wait were not observed");
                            assert_eq!(custody.has_clean_detached_stdio_retirement(), !stdio_signal_failure);
                            if stdio_signal_failure {
                                assert!(custody.detached_stdio_failure().unwrap().message().contains("kill request failed"));
                                // A first observation would record the failure and return true.
                                // The delivery owner must already have done that on the actor.
                                assert!(!handle.observe_budget_external_stdio_retirement(late_key.clone(), custody.clone()).await.unwrap());
                                handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                                Box::pin(settle_independent_title(&handle, &drains, &member, independent_title.take().unwrap())).await;
                            }
                            let root = (member.namespace.as_str().to_owned(), member.root.as_str().to_owned());
                            let expected = if stop_mcp_before_response { (true, false) } else { (false, true) };
                            assert_eq!(handle.detached_external_receipt_for_tests(late_key.clone(), root).await.unwrap(), Some(expected), "local cleanup cannot substitute for original result or archive evidence");
                        }
                        if stop_mcp_before_handoff || stop_mcp_before_response {
                            Box::pin(async {
                                assert!(!handle.complete_joined_budget_external_action(late_key.clone(), custody.unwrap()).await.unwrap());
                                let (transport_owned, _) = handle.budget_mcp_schema_probe_for_tests(turn.clone(), action.clone(), "fixture".into(), false).await.unwrap();
                                assert!(!transport_owned, "stopped transport was returned for reuse");
                            }).await;
                            late_external_key = Some(late_key);
                        }
                        if stop_mcp_before_response {
                            assert!(accepted_external_result.lock().unwrap().is_none());
                        } else if !accepted_external_result.lock().unwrap().as_ref().is_some_and(|(owner, id, status)| owner == &turn && id == action && *status == mez_agent::ActionStatus::Succeeded) {
                            if stop_mcp_before_handoff {
                                return Err("Stop discarded the successful original MCP result before actor handoff".to_owned());
                            }
                            return Err("original external result was not successfully actor-accepted".to_owned());
                        }
                        if mode == CompletionCase::McpBeforeRecross
                            && !Box::pin(handle.drain_hook_side_effects(64)).await.unwrap().is_empty()
                        {
                            return Err("issued MCP claim admitted a new pre- or post-MCP hook after recross".to_owned());
                        }
                        if handle.claim_approved_external_action(turn.clone(), action.clone()).await.unwrap().is_some() {
                            return Err("external offer was claimable twice".to_owned());
                        }
                        if refuse_external_archive {
                            let (_, conversation, _, _) = external_archive.as_ref().unwrap();
                            let (turn, action, attempt) = late_external_key.as_ref().unwrap();
                            Box::pin(wait_for_late_archive_append(
                                &handle, conversation, turn, action, attempt, true,
                            )).await.map_err(|error| error.to_string())?;
                        }
                        run_fixture_bookkeeping(&handle, refuse_external_archive).await.map_err(|error| error.to_string())?;
                        Ok(published)
                        }).await;
                    }
                    if mode == CompletionCase::NativeClaimRegression {
                        if !handle.reconcile_budget_activity(&turn).await.unwrap() {
                            return Err("original root observation was not adopted".to_owned());
                        }
                        let original = store.budget_account(&member.root).unwrap();
                        let mut regressed = original.clone();
                        regressed.known.input = 0;
                        let writer = rusqlite::Connection::open(store.path()).unwrap();
                        writer.execute("UPDATE budget_roots SET body=?1 WHERE id=?2", rusqlite::params![serde_json::to_string(&regressed).unwrap(), member.root.as_str()]).unwrap();
                        let refused = handle.claim_native_shell_action(turn.clone(), action.clone()).await.unwrap().is_none();
                        writer.execute("UPDATE budget_roots SET body=?1 WHERE id=?2", rusqlite::params![serde_json::to_string(&original).unwrap(), member.root.as_str()]).unwrap();
                        drop(writer);
                        if !refused { return Err("native claim bypassed the observed accounting-integrity fence".to_owned()); }
                        if counter.exists() { return Err("integrity-refused native offer executed".to_owned()); }
                    }
                    if mode == CompletionCase::ClaimWriterContention {
                        let writer = rusqlite::Connection::open(store.path()).unwrap();
                        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
                        let refused = handle.claim_native_shell_action(turn.clone(), action.clone()).await.unwrap().is_none();
                        writer.execute_batch("ROLLBACK").unwrap();
                        if !refused { return Err("native claim bypassed the original accounting/policy writer".to_owned()); }
                        if counter.exists() { return Err("writer-held native offer executed".to_owned()); }
                    }
                    if matches!(mode, CompletionCase::CaptureRefusal | CompletionCase::ReaderPanic) {
                        handle.inject_budget_activity_fault(turn.clone(), mode == CompletionCase::ReaderPanic).await.unwrap();
                        if handle.claim_native_shell_action(turn.clone(), action.clone()).await.unwrap().is_some() {
                            return Err("unavailable budget qualification granted native action".to_owned());
                        }
                        if counter.exists() { return Err("refused original offer executed".to_owned()); }
                        if !handle.agent_turn_is_running(&turn).await.unwrap() {
                            return Err("local budget qualification terminalized original owner".to_owned());
                        }
                    }
                    if mode == CompletionCase::ClaimRecross {
                        super::remember_retirement::publish_policy(&store, "claim-recross", 'e', BudgetLimits {
                            input: TokenLimit::Limited(11), output: TokenLimit::Limited(3),
                        }).await;
                        if handle.claim_native_shell_action(turn.clone(), action.clone()).await.unwrap().is_some() {
                            return Err("prepared native action claimed after budget recross".to_owned());
                        }
                        if counter.exists() { return Err("unclaimed native candidate executed".to_owned()); }
                        super::remember_retirement::publish_policy(&store, "claim-insufficient", 'f', BudgetLimits {
                            input: TokenLimit::Unlimited, output: TokenLimit::Limited(3),
                        }).await;
                        if handle.claim_native_shell_action(turn.clone(), action.clone()).await.unwrap().is_some() {
                            return Err("one exhausted dimension did not retain native candidate".to_owned());
                        }
                        super::remember_retirement::publish_policy(&store, "claim-sufficient", 'a', BudgetLimits::default()).await;
                    }
                    if mode == CompletionCase::NativeCaptureDrop {
                        let crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(work) = prepare_native(turn.clone(), action.clone()).await.unwrap() else {
                            return Err("original offer did not capture native claim work".to_owned());
                        };
                        drop(work);
                    }
                    // The native branch carries large actor request/response
                    // futures that pane-approval cases never need to poll.
                    let finished_early = Box::pin(async {
                    let preclaimed = if matches!(mode, CompletionCase::NativeClaimBeforeRecross | CompletionCase::NativeClaimDrop | CompletionCase::NativeClaimPause | CompletionCase::NativeClaimStop | CompletionCase::NativeReadObserverDrop) {
                        let crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(mut work) = prepare_native(turn.clone(), action.clone()).await.unwrap() else {
                            return Err("original offer did not prepare a native claim".to_owned());
                        };
                        let claim = if mode == CompletionCase::NativeReadObserverDrop {
                            let (entered, release) = work.gate_native_writer_for_tests();
                            let mut writer = tokio::task::spawn_blocking(move || work.execute());
                            tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.unwrap();
                            let mut borrowed = Box::pin(async { (&mut writer).await });
                            let pending = borrowed.as_mut().now_or_never().is_none();
                            drop(borrowed);
                            let coalesced = matches!(prepare_native(turn.clone(), action.clone()).await.unwrap(), crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused);
                            release.send(()).unwrap();
                            let claim = writer.await.unwrap();
                            if !pending || !coalesced { return Err("borrowed observer cancellation released a live original writer".to_owned()); }
                            claim
                        } else { tokio::task::spawn_blocking(move || work.execute()).await.unwrap() };
                        if !matches!(prepare_native(turn.clone(), action.clone()).await.unwrap(), crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused) {
                            return Err("a second query borrowed the original native claim".to_owned());
                        }
                        if mode == CompletionCase::NativeClaimDrop {
                            drop(claim);
                            None
                        } else if mode == CompletionCase::NativeClaimStop {
                            handle.execute_agent_shell_command(primary.clone(), "/stop".into()).await.unwrap();
                            if finish_native(claim).await.unwrap().is_some() || counter.exists() {
                                return Err("native budget claim revived a stopped owner".to_owned());
                            }
                            return Ok(true);
                        } else if mode == CompletionCase::NativeClaimPause {
                            waiting::browser_input(&handle, &primary, b"/list-agents --all\r").await;
                            waiting::browser_input(&handle, &primary, b"p").await;
                            waiting::assert_browser_paused(&handle, "%1", true).await;
                            if finish_native(claim).await.unwrap().is_some() || counter.exists() {
                                return Err("native budget claim bypassed human pause".to_owned());
                            }
                            waiting::browser_input(&handle, &primary, b"p").await;
                            waiting::assert_browser_paused(&handle, "%1", false).await;
                            // Explicit human Resume intentionally supersedes
                            // unissued candidates; it must not revive this offer.
                            if claim_native(turn.clone(), action.clone()).await.unwrap().is_some() || counter.exists() {
                                return Err("human Resume revived a superseded native offer".to_owned());
                            }
                            return Ok(true);
                        } else {
                            if mode == CompletionCase::NativeClaimBeforeRecross {
                                Box::pin(async {
                                    let store = store.clone();
                                    let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
                                        id: "post-native-claim-root-a".into(),
                                        namespace: member.namespace.clone(),
                                        root: member.root.clone(),
                                        input: Some(mez_agent::token_budget::BudgetOverride::Explicit(TokenLimit::Limited(0))),
                                        output: Some(mez_agent::token_budget::BudgetOverride::Explicit(TokenLimit::Limited(0))),
                                    };
                                    tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation)).await.unwrap().unwrap();
                                }).await;
                            } else {
                                super::remember_retirement::publish_policy(&store, "post-native-claim", 'e', BudgetLimits {
                                    input: TokenLimit::Limited(0), output: TokenLimit::Limited(0),
                                }).await;
                            }
                            Some(finish_native(claim).await.unwrap()
                                .ok_or_else(|| "later budget edit revoked an already native-claimed effect".to_owned())?)
                        }
                    } else { None };
                    let native = if let Some(native) = preclaimed { native } else {
                        claim_native(turn.clone(), action.clone()).await.unwrap()
                            .ok_or_else(|| "original native offer did not claim".to_owned())?
                    };
                    if mode == CompletionCase::MonitorError {
                        let owner = NativeWorkerOwner::register(&native).unwrap();
                        fault_owner = Some(owner.clone());
                        let monitor_owner = owner.clone();
                        let finished = native_finished.clone();
                        spawn_owned_native_agent_worker(&mut native_workers, &mut native_owners, owner, async move {
                            let (progress, _) = tokio::sync::watch::channel(None);
                            let (entered, started) = tokio::sync::oneshot::channel();
                            monitor_owner.start(native, progress, move |dispatch, progress| {
                                let _ = entered.send(());
                                // A real retained blocking writer remains live until
                                // exact owner retirement cancels this genuine dispatch.
                                let deadline = std::time::Instant::now() + Duration::from_secs(8);
                                let cancelled = dispatch.cancellation.flag();
                                while !cancelled.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                                let result = crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
                                finished.store(true, Ordering::SeqCst);
                                result
                            }).await?;
                            // Retiring a still-queued blocking task is valid but
                            // does not exercise this running-closure cleanup cut.
                            tokio::time::timeout(Duration::from_secs(5), started).await
                                .map_err(|_| MezError::invalid_state("native fixture closure entry timed out"))?
                                .map_err(|_| MezError::invalid_state("native fixture closure entry lost"))?;
                            Err(MezError::invalid_state("injected completion native monitor error"))
                        });
                    } else if mode == CompletionCase::NativeClaimBeforeRecross {
                        Box::pin(async {
                            let competing_dispatch = stop_while_held.then(|| native.clone());
                            let cancellation = native.cancellation.flag();
                            let (produced, result_held) = tokio::sync::oneshot::channel();
                            let (release, gate) = std::sync::mpsc::channel();
                            let monitor = spawn_native_shell_action_worker(&mut native_workers, &mut native_owners, handle.clone(), native,
                                move |dispatch, progress| {
                                    let outcome = crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
                                    let _ = produced.send(());
                                    // Dropping the sender on a failed assertion also releases the original worker.
                                    assert!(matches!(
                                        gate.recv_timeout(Duration::from_secs(8)),
                                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                                    ), "original native result gate timed out");
                                    outcome
                                }).unwrap();
                            if let Some(duplicate) = &competing_dispatch {
                                assert!(spawn_native_shell_action_worker(&mut native_workers, &mut native_owners, handle.clone(), duplicate.clone(),
                                    |_, _| panic!("duplicate before first poll reached the executor")).is_none());
                                assert_eq!(native_workers.len(), 1, "duplicate registered a second monitor before first poll");
                                assert_eq!(native_owners.len(), 1);
                                assert!(!cancellation.load(Ordering::SeqCst));
                            }
                            tokio::time::timeout(Duration::from_secs(5), result_held).await
                                .map_err(|_| "original native worker did not produce its result".to_owned())?
                                .map_err(|_| "original native worker disappeared".to_owned())?;
                            assert_eq!(std::fs::read(&counter).unwrap(), b"x");
                            assert!(!monitor.is_finished(), "native monitor finished before its worker was released");
                            if let Some(duplicate) = competing_dispatch {
                                assert!(spawn_native_shell_action_worker(&mut native_workers, &mut native_owners, handle.clone(), duplicate,
                                    |_, _| panic!("duplicate while running reached the executor")).is_none());
                                assert_eq!(native_workers.len(), 1, "duplicate registered a second monitor during execution");
                                assert_eq!(native_owners.len(), 1);
                                assert!(!cancellation.load(Ordering::SeqCst),
                                    "a rejected registration signalled the original worker");
                            }
                            handle.execute_terminal_command(primary.clone(), "zoom-pane".into()).await.unwrap();
                            for _ in 0..2 {
                                assert!(handle.refresh_completion_budget_activity(&turn).await.unwrap());
                                let text = waiting::budget_notice_text(&handle).await;
                                let notice = text.lines().map(|line| line.trim().trim_start_matches('│').trim()).collect::<Vec<_>>().join(" ");
                                let expected = format!("session token budget draining; root {}; original native shell settlement pending", member.root.as_str());
                                assert_eq!(notice.matches(&expected).count(), 1, "{text}");
                                // Pause skips the late-archive probe, not the original
                                // completion group's saved transcript obligation.
                                let archive_notice = format!("session token budget draining; root {}; original required transcript settlement pending", member.root.as_str());
                                assert_eq!(notice.matches(&archive_notice).count(), 1, "{text}");
                            }
                            assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&turn).await.unwrap());
                            assert!(handle.agent_turn_is_running(&turn).await.unwrap());
                            assert!(claim_native(turn.clone(), action.clone()).await.unwrap().is_none());
                            if pause_while_held {
                                Box::pin(assert_held_native_pause(&handle, &primary)).await;
                            }
                            if pause_while_held || stop_while_held {
                                Box::pin(settle_independent_title(&handle, &drains, &member, independent_title.take().unwrap())).await;
                            }
                            if stop_while_held {
                                Box::pin(assert_held_native_stop(&handle, &primary, &turn)).await;
                                if refuse_archive {
                                    // Drain the interruption first so the injected fault can
                                    // only reach the late result's append after worker release.
                                    Box::pin(settle_external_fixture_bookkeeping(&handle)).await
                                        .map_err(|error| error.to_string())?;
                                    // Keep refusal active across every retry in the bounded
                                    // service run; two failures only deny a single poll.
                                    native_archive.as_ref().unwrap().0.fail_transcript_append_attempts(u8::MAX);
                                }
                                assert!(!native_owners.is_empty(), "Stop retired host worker custody before join");
                                let root = (member.namespace.clone(), member.root.as_str().to_owned());
                                assert!(handle.native_shell_join_pending_for_tests(root).await.unwrap(),
                                    "Stop erased the original root's outstanding join");
                            }
                            handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                            assert!(!monitor.is_finished(), "actor checks must not settle the held result");
                            release.send(()).map_err(|_| "original native result gate closed before release".to_owned())
                        }).await?;
                    } else {
                        spawn_native_shell_action_worker(&mut native_workers, &mut native_owners, handle.clone(), native,
                            crate::runtime::execute_native_shell_dispatch_with_progress).unwrap();
                    }
                    let result = tokio::time::timeout(Duration::from_secs(8), native_workers.join_next_with_id()).await
                        .map_err(|_| "original native monitor did not finish".to_owned())?.unwrap();
                    if stop_while_held {
                        let root = (member.namespace.clone(), member.root.as_str().to_owned());
                        assert!(!handle.native_shell_join_pending_for_tests(root).await.unwrap(),
                            "original join still pending before any result delivery");
                    }
                    let original_native_joined = matches!(&result,
                        Ok((_, Ok(Some((RuntimeEvent::NativeShell(outcome), _)))))
                            if outcome.turn_id == turn && &outcome.action_id == action
                                && outcome.result.is_ok() && outcome.direct_workload_cleanup_verified
                                && outcome.worker_retirement == crate::runtime::RuntimeNativeWorkerRetirement::JoinedWithOutcome);
                    if stop_while_held
                        && let Ok((_, Ok(Some((RuntimeEvent::NativeShell(outcome), _))))) = &result
                    {
                        Box::pin(assert_late_native_delivery_inert(&handle, outcome, true)).await;
                        late_native_outcome = Some(Box::new(outcome.clone()));
                    }
                    let recorded = Box::pin(record_owned_agent_provider_worker(result, &handle, &mut report, &mut native_owners, &drains)).await;
                    if mode == CompletionCase::MonitorError
                        && (native_owners.is_empty() || native_finished.load(Ordering::SeqCst)) {
                        return Err("fault did not retain outstanding native custody".to_owned());
                    }
                    recorded.map_err(|error| error.to_string())?;
                    if mode == CompletionCase::NativeClaimBeforeRecross {
                        assert!(original_native_joined, "joined native monitor did not return the successful original result with verified direct workload cleanup");
                        assert!(native_owners.is_empty(), "original monitor custody was not retired");
                    }
                    if stop_while_held {
                        Box::pin(assert_original_native_turn_stopped(&handle, &turn)).await;
                        Box::pin(assert_late_native_delivery_inert(&handle, late_native_outcome.as_deref().unwrap(), false)).await;
                    }
                    if mode == CompletionCase::NativeClaimBeforeRecross
                        && !handle.drain_hook_side_effects(64).await.unwrap().is_empty()
                    {
                        return Err("issued native shell claim admitted a new post-shell hook after recross".to_owned());
                    }
                    if let Some((transcripts, conversation)) = &native_archive {
                        if stop_while_held {
                            Box::pin(assert_stopped_native_archive_after_join(&handle, transcripts, conversation, &turn, late_native_outcome.as_deref().unwrap(), refuse_archive))
                                .await.map_err(|error| error.to_string())?;
                        } else {
                            // Root B must retire its physical request while the joined
                            // original result still awaits A's transcript writer.
                            assert_eq!(archived_native_result_count(transcripts, conversation, &turn).unwrap(), 0);
                            Box::pin(settle_independent_title(&handle, &drains, &member, independent_title.take().unwrap())).await;
                            assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&turn).await.unwrap());
                            Box::pin(assert_native_archive_after_join(&handle, transcripts, conversation, &turn))
                                .await.map_err(|error| error.to_string())?;
                        }
                    }
                    if handle.claim_native_shell_action(turn.clone(), action.clone()).await.unwrap().is_some() {
                        return Err("native candidate was claimable twice".to_owned());
                    }
                    Ok(false)
                    }).await?;
                    if finished_early {
                        return Ok(true);
                    }
                }
                let mut duplicate = RuntimeEventBatch::new();
                duplicate.push(event);
                if submit(duplicate).await.unwrap().applied != 0 {
                    return Err("duplicate Completed reapplied response".to_owned());
                }
            }
            Ok(published)
            }).await
        })).catch_unwind().await;
        // Own and join the actual monitor before collecting producer drains.
        if !joined {
            if !worker.is_finished() {
                worker.abort();
            }
            let _ = worker.await;
        }
        // Join the actual native monitor (including on exercise failure), then
        // settle its retained worker outcome before snapshotting request drains.
        // A consumed error join can leave its actual producer in the owner
        // map. The full retirement boundary visits those retained entries too.
        let mut failures = ProviderCleanupFailures::default();
        let mut native_cleanup_error = retire_agent_provider_workers(
            &mut native_workers,
            &handle,
            &drains,
            &mut native_owners,
            &mut failures,
        )
        .await
        .err();
        let retired_without_fallback = native_owners.is_empty()
            && (fault_owner.is_none() || native_finished.load(Ordering::SeqCst));
        drop(native_owners);
        // Safety-only fallback makes the RED assertion cleanup-safe. It is
        // deliberately excluded from the primary retirement oracle above.
        if !retired_without_fallback {
            let owner = fault_owner.as_ref().unwrap();
            let result = owner.retire("completion fixture safety retirement").await;
            match result {
                Ok(outcome) => {
                    let mut batch = RuntimeEventBatch::new();
                    batch.push(RuntimeEvent::NativeShell(outcome));
                    if let Err(error) = handle.submit_runtime_events(batch).await {
                        native_cleanup_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    native_cleanup_error.get_or_insert(error);
                }
            }
        }
        drop(fault_owner);
        server.abort();
        let server_result = server.await;
        if let Some(server) = external_server {
            server.abort();
            let _ = server.await;
        }
        let cleanup = async {
            let pending: Vec<_> = drains.lock().unwrap().values().cloned().collect();
            for drain in &pending {
                drain.abort.abort();
                drain.completed.observe().await;
            }
            for drain in &pending {
                flush_pending_provider_observations(&handle, &drain.pending).await?;
            }
            if !detach_decider {
                handle
                    .execute_agent_shell_command(primary, "/stop".into())
                    .await?;
            }
            if external && !refuse_external_archive {
                settle_external_fixture_bookkeeping(&handle).await?;
            }
            handle.shutdown().await
        }
        .await;
        (
            exercise,
            server_result,
            cleanup.and(native_cleanup_error.map_or(Ok(()), Err)),
            retired_without_fallback,
            late_native_outcome,
            late_external_key,
        )
    });
    let (
        exercise,
        server_result,
        cleanup,
        retired_without_fallback,
        late_native_outcome,
        late_external_key,
    ) = control.await;
    let mut exit = actor.await.unwrap();
    if let Some((_, process)) = &mut pane {
        process.terminate(Duration::from_millis(100)).unwrap();
    }
    let mcp_cleanup = if let Some(fixture) = mcp_fixture {
        fixture.stop().await
    } else {
        Ok(())
    };
    exit.service.terminate_all_pane_processes().unwrap();
    if (deny_audit_refused || project_denial) && matches!(&exercise, Ok(Ok(_))) {
        let retained = exit
            .service
            .retained_completion_execution_for_tests(&turn)
            .unwrap();
        assert_eq!(retained.terminal_state, AgentTurnState::Failed);
        assert_eq!(
            retained
                .action_results
                .iter()
                .map(|slot| slot.status)
                .collect::<Vec<_>>(),
            [
                mez_agent::ActionStatus::Denied,
                mez_agent::ActionStatus::Succeeded,
                mez_agent::ActionStatus::Cancelled
            ]
        );
        let evidence = exit.service.completion_evidence_for_tests(&turn);
        let settlement = &evidence["completion_settlement"];
        assert_eq!(settlement["turn_id"], turn);
        assert_eq!(
            settlement["required_failures"][0]["stage"],
            if deny_project_write_failure {
                "search_pane_denial_rule"
            } else {
                "search_pane_denial_approval_audit"
            }
        );
        if project_denial {
            assert!(
                !exit.service.config_layers().iter().any(|layer| {
                    layer.path.as_deref()
                        == Some(
                            &denial_audit_path
                                .parent()
                                .unwrap()
                                .join(".mezzanine/config.toml"),
                        )
                }),
                "failed persistence installed a live project rule"
            );
            assert_eq!(
                settlement["required_failures"][0]["error_kind"],
                "internal_error"
            );
        }
        assert!(!exit.service.agent_provider_task_is_pending(&turn));
    }
    if refuse_external_audit && matches!(&exercise, Ok(Ok(_))) {
        let key = late_external_key.as_ref().unwrap();
        assert_budget_external_audit_refusal_archive(audit_refusal_archive.unwrap(), key, mcp);
        assert!(!exit.service.agent_provider_task_is_pending(&key.0));
    }
    let known = store.budget_account(&member.root).unwrap().known;
    let final_sibling_accounting = sibling_member.as_ref().map(|sibling| {
        (
            store.budget_account(&sibling.root).unwrap().known,
            budget_receipts_for_root(&store, &member),
            budget_receipts_for_root(&store, sibling),
            rows(&store, "budget_receipts"),
        )
    });
    let effects = std::fs::read(&counter).unwrap_or_default();
    let stdio_calls =
        stdio_mcp.then(|| std::fs::read(root.0.as_ref().unwrap().join("stdio-calls")));
    let outstanding: i64 = rusqlite::Connection::open(store.path()).unwrap().query_row(
        "SELECT COUNT(*) FROM (SELECT id FROM budget_attempts WHERE terminal=0 UNION SELECT attempt FROM budget_admissions WHERE retired_receipt IS NULL)", [], |row| row.get(0),
    ).unwrap();
    let late_custody_matches = late_native_outcome.as_deref().is_some_and(|outcome| {
        let key = (
            outcome.turn_id.clone(),
            outcome.action_id.clone(),
            outcome.marker.clone(),
        );
        let retained = exit.service.retained_native_outcome_for_tests(&key);
        if refuse_archive {
            let mut expected = outcome.clone();
            expected.budget_worker_join = None;
            retained == Some(&expected)
        } else {
            retained.is_none()
        }
    });
    let late_external_receipt = late_external_key.as_ref().and_then(|key| {
        exit.service.detached_external_receipt_for_tests(
            key,
            &(
                member.namespace.as_str().to_owned(),
                member.root.as_str().to_owned(),
            ),
        )
    });
    // Read physical rows after the actual bookkeeping service and actor have
    // joined. Match original ownership, not a live pane or a queued proposal.
    let archived_external_rows = external_archive.map(|(store, conversation, agent, pane)| {
        store.inspect(&conversation).map(|rows| {
            rows.into_iter()
                .filter(|row| {
                    row.conversation_id == conversation
                        && row.agent_id == agent
                        && row.pane_id == pane
                        && late_external_key.as_ref().is_some_and(|key| {
                            row.turn_id == key.0
                                && row.content.contains(&key.1)
                                && row.content.contains(&key.2)
                        })
                        && row
                            .content
                            .contains("late external action result after interruption")
                })
                .collect::<Vec<_>>()
        })
    });
    if let Some((archive, conversation)) = denial_archive
        && matches!(&exercise, Ok(Ok(_)))
    {
        use mez_agent::{ContextSourceKind, TranscriptContextEvent};
        let results = archive
            .inspect(&conversation)
            .unwrap()
            .into_iter()
            .filter(|row| row.conversation_id == conversation && row.turn_id == turn)
            .filter_map(
                |row| match TranscriptContextEvent::from_transcript_content(&row.content) {
                    Some(TranscriptContextEvent::ExecutionBlock {
                        source: ContextSourceKind::ActionResult,
                        label,
                        content,
                        ..
                    }) => Some((label, content)),
                    _ => None,
                },
            )
            .collect::<Vec<_>>();
        let [
            (search_label, search),
            (pane_label, pane),
            (cancelled_label, cancelled),
        ] = results.as_slice()
        else {
            panic!("expected exactly three durable results in the original turn: {results:?}");
        };
        let search_id = search_label.strip_prefix("action result ").unwrap();
        let pane_id = pane_label.strip_prefix("action result ").unwrap();
        let cancelled_id = cancelled_label.strip_prefix("action result ").unwrap();
        assert_ne!(search_id, pane_id);
        assert!(cancelled_id != search_id && cancelled_id != pane_id);
        assert_eq!(
            cancelled.lines().next().unwrap(),
            format!("[action_result {cancelled_id} shell_command cancelled]")
        );
        let search_status = if successful_search {
            "succeeded"
        } else {
            "failed"
        };
        assert_eq!(
            search.lines().next().unwrap(),
            format!("[action_result {search_id} web_search {search_status}]")
        );
        assert_eq!(
            pane.lines().next().unwrap(),
            format!("[action_result {pane_id} shell_command denied]")
        );
        assert!(
            pane.lines()
                .any(|line| line.starts_with("error: approval_disapproved "))
        );
    }
    drop((exit, handle, drains));
    // The stdio cases prove the child's wait and both pump joins in the
    // exercise itself. On a failed exercise, Drop is not that proof.
    if !stdio_mcp || (matches!(&exercise, Ok(Ok(_))) && cleanup.is_ok() && mcp_cleanup.is_ok()) {
        root.cleanup();
    }
    cleanup.unwrap();
    mcp_cleanup.unwrap();
    assert!(server_result.unwrap_err().is_cancelled());
    let published = match exercise {
        Ok(Err(error)) if mode == CompletionCase::MonitorError => {
            assert!(
                error.contains("injected completion native monitor error"),
                "original monitor cause lost: {error}"
            );
            assert!(
                native_finished.load(Ordering::SeqCst),
                "safety retirement did not destroy writer"
            );
            assert!(
                retired_without_fallback,
                "primary cleanup dropped retained native writer"
            );
            true
        }
        Ok(result) => result.unwrap(),
        Err(panic) => std::panic::resume_unwind(panic),
    };
    assert_eq!(published, !stop);
    if matches!(
        mode,
        CompletionCase::ExternalDispatchAbandoned
            | CompletionCase::ExternalDispatchAbandonedAfterStop
    ) {
        assert!(late_external_key.is_some());
        assert!(
            late_external_receipt.is_none(),
            "Stop retained a never-enrolled HTTP attempt"
        );
    } else if stop_mcp_before_response {
        assert!(
            matches!(late_external_receipt, Some((true, None))),
            "joined cancellation must retain uncertainty without a raw result"
        );
    } else if stop_mcp_before_handoff && !refuse_external_archive {
        let rows = archived_external_rows.unwrap().unwrap();
        assert_eq!(
            rows.len(),
            1,
            "the original MCP result must have exactly one durable late evidence row"
        );
        let row = &rows[0];
        let key = late_external_key.as_ref().unwrap();
        assert_eq!(row.role, mez_agent::TranscriptRole::System);
        let payload: serde_json::Value = serde_json::from_str(
            row.content
                .strip_prefix("[late external action result after interruption/v1]")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "action_id": key.1, "attempt": key.2, "automatic_replay": false,
                "local_result": {"action_status": "succeeded", "executor_error": false, "mcp_tool_error": false},
            })
        );
        assert!(mez_agent::TranscriptContextEvent::from_transcript_content(&row.content).is_none());
        assert!(
            mez_agent::transcript::transcript_literal_context_block(row, "late result".into())
                .is_none()
        );
        assert!(
            if stdio_signal_failure {
                matches!(late_external_receipt, Some((false, Some(Ok(_)))))
            } else {
                late_external_receipt.is_none()
            },
            "positive append ACK must release raw custody only after clean retirement"
        );
    } else if refuse_external_archive {
        assert!(archived_external_rows.unwrap().unwrap().is_empty());
        let Some((false, Some(Ok(result)))) = late_external_receipt else {
            panic!("original joined result is missing from actor custody");
        };
        let key = late_external_key.unwrap();
        assert_eq!(
            (result.turn_id.as_str(), result.action_id.as_str()),
            (key.0.as_str(), key.1.as_str())
        );
        assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
        let payload: serde_json::Value =
            serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "server": "fixture", "tool": "echo", "is_error": false,
                "content": [{"type": "text", "text": "original MCP result"}],
                "structured_content": null,
            })
        );
    }
    if stop_while_held {
        assert!(
            late_custody_matches,
            "late result custody disagrees with the writer outcome"
        );
    }
    assert_eq!(
        sends.load(Ordering::SeqCst),
        1,
        "hold/release must not repeat inference"
    );
    assert_eq!(
        known,
        UsageTotals {
            input: 11,
            output: 3
        }
    );
    if let Some((sibling_usage, original_receipts, sibling_receipts, total_receipts)) =
        final_sibling_accounting
    {
        assert_eq!(
            sibling_usage,
            UsageTotals {
                input: 2,
                output: 1
            }
        );
        assert_eq!(
            (original_receipts, sibling_receipts, total_receipts),
            (2, 2, 4)
        );
    }
    assert_eq!(outstanding, 0);
    if let Some(calls) = stdio_calls {
        assert_eq!(
            calls.unwrap(),
            b"call",
            "the original stdio exchange must issue once"
        );
    } else if external && !search {
        assert_eq!(
            external_count.load(Ordering::SeqCst),
            usize::from(!matches!(
                mode,
                CompletionCase::ExternalPause
                    | CompletionCase::ExternalStop
                    | CompletionCase::ExternalDispatchAbandoned
                    | CompletionCase::ExternalDispatchAbandonedAfterStop
                    | CompletionCase::McpPostFence
                    | CompletionCase::McpSchemaDrift
                    | CompletionCase::McpStop
            )),
            "only the original external HTTP effect may execute"
        );
    }
    assert_eq!(
        effects,
        if adopt
            && !external
            && !matches!(
                mode,
                CompletionCase::StopBeforeAdoption
                    | CompletionCase::PaneContainment
                    | CompletionCase::PaneResolution
                    | CompletionCase::PaneResolutionHook
                    | CompletionCase::PaneCapability
                    | CompletionCase::PaneApproval
                    | CompletionCase::PaneApprovalReady
                    | CompletionCase::SearchWithPaneApproval
                    | CompletionCase::SuccessfulSearchWithPaneApproval
                    | CompletionCase::SearchSpawnConflictWithPaneApproval
                    | CompletionCase::FailedSearchWithSpawnAndPaneApproval
                    | CompletionCase::SearchShellConflictWithPaneApproval
                    | CompletionCase::SearchWithPaneDenial
                    | CompletionCase::FailedSearchWithPaneDenial
                    | CompletionCase::SearchPaneDenialAuditRefusal
                    | CompletionCase::SearchPaneDenialPhysicalAuditFailure
                    | CompletionCase::SearchPaneDenialProjectWriteFailure
                    | CompletionCase::SearchLocalFailureWithPaneApproval
                    | CompletionCase::UnavailableSearchWithPaneRedirect
                    | CompletionCase::PaneApprovalDetached
                    | CompletionCase::PaneApprovalReplacement
                    | CompletionCase::PaneApprovalDirectoryChanged
                    | CompletionCase::PaneApprovalSiblings
                    | CompletionCase::PaneApprovalModeChanged
                    | CompletionCase::PanePatchApproval
                    | CompletionCase::MonitorError
                    | CompletionCase::NativeClaimPause
                    | CompletionCase::NativeClaimStop
            )
        {
            b"x".as_slice()
        } else {
            b"".as_slice()
        },
        "only the once-adopted original candidate may execute"
    );
}
