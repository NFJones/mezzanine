//! A policy notification can race an original query or its uncollected denial.
//! It retains a bounded wake obligation, never a writer/effect grant.
use super::*;

#[tokio::test]
async fn budget_config_policy_notice_survives_original_query_custody() {
    for theme in [false, true] {
        for projection in [false, true] {
            for timing in [
                "prepared",
                "uncollected",
                "dropped",
                "paused",
                "stopped",
                "rebound",
            ] {
                Box::pin(qualify(theme, projection, timing)).await;
            }
        }
    }
}

/// These are real repository transactions, not a claim of primary-file
/// publication. Their independent revisions exercise the staged notice port.
async fn change_policy(
    store: &TokenUsageStore,
    member: &BudgetMembership,
    projection: bool,
    limited: bool,
) -> crate::runtime::RuntimeBudgetPolicyRevision {
    let input = if limited {
        TokenLimit::Limited(0)
    } else {
        TokenLimit::Unlimited
    };
    if !projection {
        policy(store, member, input, TokenLimit::Unlimited).await;
        return crate::runtime::RuntimeBudgetPolicyRevision::RootPolicy(
            store.budget_account(&member.root).unwrap().policy_revision,
        );
    }
    let store = store.clone();
    let revision = tokio::task::spawn_blocking(move || {
        use crate::storage::token_usage::budget::policy_projection::{
            BudgetConfigPolicy, BudgetPolicyPublication,
        };
        let current = store.budget_policy_projection().unwrap();
        let previous = current.committed.unwrap();
        let operation = BudgetPolicyPublication {
            namespace: current.namespace,
            id: mez_agent::token_budget::BudgetReceiptId::new(
                crate::storage::token_usage::new_token_usage_event_id(),
            )
            .unwrap(),
            expected_revision: current.revision,
            previous_digest: previous.digest,
            proposed: BudgetConfigPolicy {
                source: previous.source,
                digest: format!("{:064x}", current.revision + 1),
                limits: BudgetLimits {
                    input,
                    output: TokenLimit::Unlimited,
                },
            },
            supersedes: None,
        };
        store.begin_budget_policy_publication(&operation).unwrap();
        store
            .reconcile_budget_policy_publication(&operation, &operation.proposed.digest)
            .unwrap()
            .revision
    })
    .await
    .unwrap();
    crate::runtime::RuntimeBudgetPolicyRevision::Projection(revision)
}

async fn qualify(theme: bool, projection: bool, timing: &str) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().join("config.toml");
    service.set_config_root(root.0.as_ref().unwrap().clone());
    service.permission_policy_mut().set_approval_bypass(true);
    let exercise = std::panic::AssertUnwindSafe(async {
        let mut layers = service.config_layers().to_vec();
        layers[0].scope = crate::config::ConfigScope::Primary;
        layers[0].path = Some(path.clone());
        let text = layers[0].text.clone();
        service.replace_config_layers_async(layers).await.unwrap();
        std::fs::write(&path, &text).unwrap();
        service.remove_claimed_agent_provider_task(&dispatch.turn.turn_id);
        let response = config_execution(&dispatch, theme).await;
        service
            .apply_agent_provider_execution_async_for_tests(
                &dispatch.turn,
                &dispatch.model_profile,
                response,
            )
            .await
            .unwrap();
        let mut initial = revision_observation::offers(&mut service);
        assert_eq!(initial.len(), 1);
        let original = initial.remove(0);
        let turn = &dispatch.turn.turn_id;
        change_policy(&store, &member, projection, true).await;
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&original)
        else {
            panic!("first query")
        };
        let denied = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(!service.finish_budget_config_phase(*denied).await.unwrap());
        assert!(service.budget_persistence_is_numerically_held(turn));
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&original)
        else {
            panic!("original retry")
        };
        let mut query = Some(query);
        let mut denied = None;
        if timing != "prepared" {
            let work = query.take().unwrap();
            denied = Some(
                tokio::task::spawn_blocking(move || work.execute())
                    .await
                    .unwrap(),
            );
        }
        // The original query/result still owns the cell. No second descriptor
        // may be manufactured until it actually releases that reservation.
        service.defer_budget_persistence_reoffer_for_tests(turn);
        let revision = change_policy(&store, &member, projection, false).await;
        let notice = crate::runtime::RuntimeBudgetPolicyNotice {
            store: store.clone(),
            root: member.root.clone(),
            revision,
        };
        service.notice_budget_policy_change(notice.clone());
        service.notice_budget_policy_change(notice.clone());
        assert!(revision_observation::offers(&mut service).is_empty());
        assert_eq!(service.reoffer_budget_persistence_work(), 0);
        if timing == "prepared" {
            // A later lowering wins even though the hint advertised a lift.
            change_policy(&store, &member, projection, true).await;
            let query = query.unwrap();
            denied = Some(
                tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap(),
            );
        }
        let denied = denied.unwrap();
        assert!(!denied.writer_claimed_for_tests());
        if matches!(timing, "paused" | "stopped" | "rebound") {
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            if timing == "paused" {
                let target = service
                    .capture_agent_lifecycle_target(&primary, "%1")
                    .unwrap();
                service
                    .pause_agent_lifecycle_target(&primary, &target)
                    .unwrap();
            } else {
                service
                    .execute_agent_shell_command(&primary, "/stop")
                    .unwrap();
                if timing == "rebound" {
                    service
                        .execute_agent_shell_command(&primary, "/new")
                        .unwrap();
                }
            }
        }
        if timing == "dropped" {
            drop(denied);
        } else {
            assert!(!service.finish_budget_config_phase(*denied).await.unwrap());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let count = service.reoffer_budget_persistence_work();
        if matches!(timing, "prepared" | "paused" | "stopped" | "rebound") {
            assert_eq!(count, 0, "newer writer denial already observed the hint");
            assert!(revision_observation::offers(&mut service).is_empty());
            if timing != "prepared" {
                assert!(matches!(
                    service.prepare_budget_config_phase(&original),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            }
        } else {
            assert_eq!(count, 1, "notice must survive original query custody");
            let mut woken = revision_observation::offers(&mut service);
            assert_eq!(woken.len(), 1);
            let resumed = woken.remove(0);
            assert_eq!(resumed, original);
            // Retrying the same notice after draining must not create another
            // offer. Neither queue removal nor caller clones grant effects.
            service.notice_budget_policy_change(notice);
            assert_eq!(service.reoffer_budget_persistence_work(), 0);
            assert!(revision_observation::offers(&mut service).is_empty());
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_config_phase(&resumed)
            else {
                panic!("resumed original")
            };
            let claimed = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(claimed.writer_claimed_for_tests());
            assert!(service.finish_budget_config_phase(*claimed).await.unwrap());
            assert_eq!(
                service.agent_turn_executions()[turn].action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
        }
    })
    .catch_unwind()
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}
