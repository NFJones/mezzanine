//! Admission boundary for worker claims that require a bounded timer lease.
//!
//! Claim state is recorded on the actor before admission, and worker dispatch
//! remains withheld until this operation succeeds. A rejected admission retires
//! only the exact undispatched owner. Provider and compaction settlement retain
//! their separate service policies; no queued unrelated work is drained here.

use super::{
    AgentId, AsyncRuntimeSessionActor, MezError, Result, RuntimeSideEffect, RuntimeTimerKey,
    RuntimeTimerKind,
};

/// Exact owner of an undispatched provider or compaction worker claim.
pub(super) enum WorkerClaimLease<'a> {
    /// Provider turn and generation validated before dispatch leaves the actor.
    Provider {
        agent_id: &'a AgentId,
        turn_id: &'a str,
        generation: u64,
    },
    /// Compaction task whose pane may retain independently leased generations.
    Compaction { pane_id: &'a str, generation: u64 },
    /// Frozen pending task whose next dispatch requires supervised backoff.
    CompactionRetry { pane_id: &'a str, generation: u64 },
}

impl WorkerClaimLease<'_> {
    /// Returns the mandatory timer identity for this exact claim.
    fn key(&self) -> RuntimeTimerKey {
        match self {
            Self::Provider {
                turn_id,
                generation,
                ..
            } => RuntimeTimerKey::new(RuntimeTimerKind::ProviderClaim, *turn_id, *generation),
            Self::Compaction {
                pane_id,
                generation,
            } => RuntimeTimerKey::new(RuntimeTimerKind::CompactionClaim, *pane_id, *generation),
            Self::CompactionRetry {
                pane_id,
                generation,
            } => RuntimeTimerKey::new(RuntimeTimerKind::CompactionRetry, *pane_id, *generation),
        }
    }

    /// Checks claim ownership without assuming the pane id alone is authority.
    fn is_current(&self, actor: &AsyncRuntimeSessionActor) -> bool {
        match self {
            Self::Provider {
                agent_id,
                turn_id,
                generation,
            } => actor
                .service
                .agent_provider_claim_matches(agent_id, turn_id, *generation),
            Self::Compaction {
                pane_id,
                generation,
            } => actor
                .service
                .agent_compaction_task_is_claimed(pane_id, *generation),
            Self::CompactionRetry {
                pane_id,
                generation,
            } => actor
                .service
                .agent_compaction_retry_delay(pane_id, *generation)
                .is_some(),
        }
    }
}

impl AsyncRuntimeSessionActor {
    /// Admits the mandatory lease before returning work to an external worker.
    /// Returns false after rejecting stale work or settling failed admission;
    /// settlement errors remain visible instead of orphaning an unleased claim.
    pub(super) fn admit_worker_claim_lease(
        &mut self,
        owner: WorkerClaimLease<'_>,
        effects: Vec<RuntimeSideEffect>,
    ) -> Result<bool> {
        self.admit_worker_claim_lease_with_refusal(owner, effects, |_, _| {})
    }

    /// The provider caller may qualify its exact negative completion event at
    /// this actual boundary, before unchanged refusal settlement clears claim
    /// attribution. Compaction and legacy no-group callers keep the same path.
    pub(super) fn admit_worker_claim_lease_with_refusal(
        &mut self,
        owner: WorkerClaimLease<'_>,
        effects: Vec<RuntimeSideEffect>,
        on_refusal: impl FnOnce(&mut crate::runtime::RuntimeSessionService, &MezError),
    ) -> Result<bool> {
        if !owner.is_current(self) {
            return Ok(false);
        }
        let key = owner.key();
        let valid = effects.iter().filter(|effect| matches!(effect,
            RuntimeSideEffect::ScheduleTimer { key: candidate, delay_ms } if candidate == &key && *delay_ms > 0
        )).count() == 1;
        let admitted = if valid {
            self.queue_runtime_side_effects(effects)
        } else {
            Err(MezError::invalid_state(
                "worker claim admission requires exactly one matching bounded lease",
            ))
        };
        let Err(error) = admitted else {
            return Ok(true);
        };
        #[cfg(test)]
        if let WorkerClaimLease::Provider {
            turn_id,
            generation,
            ..
        } = &owner
        {
            self.service
                .observe_provider_lease_refusal_for_tests(turn_id, *generation, &error);
        }
        // No await or worker handoff occurs between recording and this guard.
        // Still check identity explicitly so a future caller cannot settle a replacement.
        if owner.is_current(self) {
            on_refusal(&mut self.service, &error);
            match owner {
                WorkerClaimLease::Provider { turn_id, .. } => self
                    .service
                    .fail_configured_agent_provider_task(turn_id, &error)?,
                WorkerClaimLease::Compaction {
                    pane_id,
                    generation,
                } => {
                    self.service.reject_undispatched_agent_compaction_task(pane_id, generation, &error)
                        .map_err(|settlement_error| MezError::invalid_state(format!(
                            "compaction claim timer admission failed: {}; settlement failed: {}", error.message(), settlement_error.message()
                        )))?;
                }
                WorkerClaimLease::CompactionRetry {
                    pane_id,
                    generation,
                } => {
                    self.service
                        .fail_agent_compaction_retry_admission(pane_id, generation)?;
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::async_runtime::AsyncRuntimeActorConfig;
    use crate::host::async_runtime::actor::queue::SIDE_EFFECT_QUEUE_FULL_PREFIX;
    use crate::runtime::{RuntimeApprovedExternalActionOutcome, RuntimeSessionService};
    use crate::test_support::runtime::RuntimeServiceFixture;
    use mez_agent::{
        ActionResult, AgentAction, AgentActionPayload, AgentTurnExecution, AgentTurnState,
    };
    use mez_mux::layout::Size;

    /// Chooses real ingress/storage only, never installed owner state.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HandoffSource {
        RuntimeOnly,
        Ephemeral,
        CorrectionRuntimeOnly,
        CorrectionOriginal,
        FreshLoop,
    }

    /// Generated private fixture data, never a preserved worktree/cache path.
    struct HandoffFixtureRoot(std::path::PathBuf);

    impl Drop for HandoffFixtureRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A real completed RuntimeOnly G1 must survive refusal of its ordinary
    /// provider continuation's mandatory timer. Setup admits trusted synthetic
    /// provider output and two serialized external outcomes through production
    /// APIs; it never forges a claim/group or executes a provider, HTTP/MCP,
    /// native command, sandbox probe or assessment. The actual actor request
    /// handles preparation, provisional accounting and capacity refusal. Inspect
    /// custody BEFORE shutdown; a missing G1 is the desired baseline failure,
    /// distinct from all readiness, preparation and refusal precondition checks.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_lease_refusal_retains_original_runtime_only_completion() {
        run_completion_handoff(false, None, HandoffSource::RuntimeOnly).await;
    }

    /// Free capacity admits one actual lease and carries original chronology
    /// into the returned dispatch. A second real preparation request must not
    /// renew the same claimed work or create another claim generation. No
    /// provider is invoked; every observed effect remains inert fixture data.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_lease_acceptance_hands_off_original_group_once() {
        run_completion_handoff(true, None, HandoffSource::RuntimeOnly).await;
    }

    /// An admitted timer followed by an actual pre-dispatch queue fault must
    /// retain original source without dispatch or renewal. The existing timer
    /// may become stale after exact failed-claim settlement; it is not restarted.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_queue_failure_retains_original_completion() {
        run_completion_handoff(false, Some("after_lease"), HandoffSource::RuntimeOnly).await;
    }

    /// An actual retained input suffix after lease admission is local pressure,
    /// not an actor transport failure. Its original inputs still drain once.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_retained_pressure_returns_no_dispatch() {
        run_completion_handoff(false, Some("retained_pressure"), HandoffSource::RuntimeOnly).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_driver_survives_post_lease_retained_pressure() {
        Box::pin(run_completion_handoff(
            false,
            Some("driver_retained_pressure"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_preserves_original_on_required_cleanup_failure() {
        run_completion_handoff(
            false,
            Some("retained_pressure_task_consumer"),
            HandoffSource::RuntimeOnly,
        )
        .await;
    }

    /// Let startup recovery and one idle poll finish, then close real ingress
    /// before the next dispatch drain while the lifecycle is still Running.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn provider_driver_reports_closed_actor_ingress() {
        use crate::host::async_runtime::{
            AsyncAgentProviderServiceConfig, run_async_agent_provider_service,
        };
        use crate::runtime::RuntimeLifecycleState;
        use std::time::Duration;

        let (handle, actor) = AsyncRuntimeSessionActor::new(
            RuntimeServiceFixture::new().build(),
            AsyncRuntimeActorConfig::default(),
        )
        .unwrap();
        assert_eq!(
            *handle.lifecycle_state_watcher().borrow(),
            RuntimeLifecycleState::Running
        );
        let sender = actor.sender.clone();
        let mut saw_first_idle_poll = false;
        let mut driver = Box::pin(run_async_agent_provider_service(
            &handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(Duration::from_millis(10))
                .unwrap(),
            |polls, state| {
                if polls == 1 {
                    assert_eq!(state, RuntimeLifecycleState::Running);
                    // The first visit is before the idle wait; the second is
                    // at the top of the loop, before its next dispatch drain.
                    if saw_first_idle_poll {
                        sender.close();
                    }
                    saw_first_idle_poll = true;
                }
                polls >= 2
            },
        ));
        let mut actor = Box::pin(async move { Box::new(actor.run().await) });
        let error = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                result = &mut driver => result.expect_err("closed ingress must not become a no-dispatch reply"),
                _ = &mut actor => panic!("actor reached shutdown before the drain observed ingress loss"),
            }
        })
        .await
        .expect("driver must return the drain error");
        assert_eq!(
            error.to_string(),
            MezError::invalid_state("async runtime session actor is closed")
                .with_context("provider dispatch drain")
                .to_string()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn budget_provider_accounting_pin_requires_a_transferred_claim_reply() {
        use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
        use crate::host::async_runtime::actor::queue::SIDE_EFFECT_QUEUE_FULL_PREFIX;
        use crate::runtime::{RuntimeBudgetLegacyChoice, RuntimeSessionService};
        use crate::storage::{token_usage::TokenUsageStore, transcript::AgentTranscriptStore};
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        for case in [
            "accepted",
            "timer_full",
            "after_lease",
            "closed_reply",
            "unread_reply",
        ] {
            let path = std::env::temp_dir().join(format!(
                "mez-budget-claim-transfer-{}",
                crate::storage::token_usage::new_token_usage_event_id()
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            let root = HandoffFixtureRoot(path);
            let transcripts = root.0.join("transcripts");
            std::fs::create_dir(&transcripts).unwrap();
            std::fs::set_permissions(&transcripts, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut service = RuntimeServiceFixture::new()
                .control_socket(root.0.join("control.sock"))
                .build();
            service.set_auth_store(crate::security::auth::AuthStore::new(
                crate::security::auth::AuthPaths::under_config_root(&root.0.join("auth")),
            ));
            let store = TokenUsageStore::new(root.0.join("usage.sqlite"));
            store.initialize(1).unwrap();
            service.set_token_usage_store(store);
            service.set_agent_transcript_store(AgentTranscriptStore::new(transcripts));
            service.replace_config_layers(vec![ConfigLayer {
                name: "budget-claim-transfer".into(), path: None,
                format: ConfigFormat::Toml, scope: ConfigScope::Primary, trusted: true,
                text: "[agents]\nrouting=false\nshell_mode=\"pane\"\ndefault_provider=\"local-chat\"\ndefault_model_profile=\"default\"\n[permissions]\nsandbox=\"policy-only\"\n[providers.local-chat]\nkind=\"openai-compatible\"\nbase_url=\"http://127.0.0.1:1/v1\"\nmodels=[\"test\"]\ndefault_model=\"test\"\n[model_profiles.default]\nprovider=\"local-chat\"\nmodel=\"test\"\n".into(),
            }]).unwrap();
            let primary = service
                .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
                .unwrap();
            service
                .agent_shell_store_mut()
                .enter_or_resume("%1")
                .unwrap();
            service
                .execute_agent_shell_command(&primary, "budget claim transfer")
                .unwrap();
            let task = service.pending_agent_provider_tasks().remove(0);
            let turn_id = task.turn_id;
            let agent_id = AgentId::opaque(task.agent_id).unwrap();
            service.enable_runtime_budget_membership_for_tests();
            let enrollment = service
                .prepare_runtime_budget_membership(&turn_id)
                .unwrap()
                .unwrap();
            let outcome = tokio::task::spawn_blocking(move || enrollment.execute())
                .await
                .unwrap();
            if service.apply_runtime_budget_membership(outcome).is_err() {
                let choice = service
                    .prepare_runtime_budget_legacy_resolution(
                        &primary,
                        "%1",
                        RuntimeBudgetLegacyChoice::NewIndependent,
                    )
                    .unwrap();
                service
                    .confirm_runtime_budget_legacy_resolution(&primary, choice)
                    .unwrap();
            }
            let work = service.prepare_agent_provider_work(&turn_id).unwrap();
            let preparation = RuntimeSessionService::execute_agent_provider_preparation(work).await;
            let mut actor =
                AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default())
                    .unwrap()
                    .1;
            if case == "timer_full" {
                actor.side_effect_buffer = 1;
                actor
                    .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentProvider {
                        agent_id: agent_id.clone(),
                        turn_id: "unrelated-queued-work".into(),
                    }])
                    .unwrap();
            } else if case == "after_lease" {
                actor
                    .service
                    .set_provider_handoff_fault_for_tests("after_lease");
            }
            let (reply, receive) = tokio::sync::oneshot::channel();
            let receive = (case != "closed_reply").then_some(receive);
            actor
                .handle_request(
                    super::super::AsyncRuntimeRequest::ClaimConfiguredAgentProviderTask {
                        agent_id,
                        turn_id: turn_id.clone(),
                        preparation,
                        reply,
                    },
                )
                .await;
            assert_eq!(
                actor.timers.next_provider_claim_generation,
                1,
                "{case}: failure={:?}, readiness={:?}, budget hold={}",
                actor.service.provider_failure_cause_for_tests(&turn_id),
                actor
                    .service
                    .agent_turn_ledger()
                    .turn(&turn_id)
                    .map(|turn| (
                        turn.state,
                        actor.service.runtime_budget_membership_is_ready(turn),
                        actor
                            .service
                            .canonical_message_pending_for_conversation(&turn.conversation_id),
                    )),
                actor.service.budget_activity_inhibits_turn(&turn_id),
            );
            let pin = actor
                .service
                .transferred_provider_budget_root_for_tests(&turn_id, 1);
            assert_eq!(
                actor.timers.provider_claim.contains_key(&turn_id),
                case != "timer_full",
                "{case}"
            );
            match case {
                "accepted" => {
                    let dispatch = receive.unwrap().await.unwrap().unwrap().unwrap();
                    let member = &dispatch.budget_owner.as_ref().unwrap().member;
                    assert_eq!(
                        pin,
                        Some(Some(&(
                            member.namespace.clone(),
                            member.root.as_str().to_owned()
                        )))
                    );
                }
                "timer_full" => {
                    assert!(receive.unwrap().await.unwrap().unwrap().is_none());
                    let (_, _, error) = actor.service.provider_lease_refusal_for_tests().unwrap();
                    assert!(error.message().starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX));
                    assert_eq!(pin, Some(None));
                }
                "after_lease" => {
                    let error = receive.unwrap().await.unwrap().err().unwrap();
                    assert_eq!(
                        error.message(),
                        "injected post-lease provider queue failure"
                    );
                    assert_eq!(pin, Some(None));
                }
                "closed_reply" => {
                    assert!(actor.service.agent_provider_task_is_claimed(&turn_id));
                    assert_eq!(pin, Some(None));
                }
                "unread_reply" => {
                    assert!(matches!(pin, Some(Some(_))));
                    actor
                        .service
                        .execute_agent_shell_command(&primary, "/stop")
                        .unwrap();
                    assert!(!actor.service.agent_provider_task_is_claimed(&turn_id));
                    let _ = actor
                        .drain_agent_provider_dispatch_side_effects(16)
                        .unwrap();
                    assert!(matches!(
                        actor
                            .service
                            .transferred_provider_budget_root_for_tests(&turn_id, 1),
                        Some(Some(_))
                    ));
                    drop(receive);
                    let _ = actor
                        .drain_agent_provider_dispatch_side_effects(16)
                        .unwrap();
                    assert_eq!(
                        actor
                            .service
                            .transferred_provider_budget_root_for_tests(&turn_id, 1),
                        None
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    /// Nested original-backing capture cannot remove a still-required live
    /// consumer context. A fault after entering that consumer stays secondary,
    /// and duplicate failure ingress must not repeat task/loop/routed effects.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_refusal_context_consumer_failure_keeps_original_source() {
        run_completion_handoff(false, Some("task_consumer"), HandoffSource::RuntimeOnly).await;
    }

    /// Actual RuntimeOnly correction transfer must remain a legal next claim.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_correction_runtime_only_accepts_transferred_original() {
        run_completion_handoff(true, None, HandoffSource::CorrectionRuntimeOnly).await;
    }

    /// RuntimeOnly refusal needs actual transferred failure source, not absence.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_correction_runtime_only_refusal_retains_transferred_original() {
        run_completion_handoff(false, None, HandoffSource::CorrectionRuntimeOnly).await;
    }

    /// Original-store correction carries its actual accepted source to admission.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_correction_original_store_accepts_transferred_original() {
        run_completion_handoff(true, None, HandoffSource::CorrectionOriginal).await;
    }

    /// Refusal cannot substitute provider-error source for original-store G1.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_correction_original_store_refusal_retains_transferred_original() {
        run_completion_handoff(false, None, HandoffSource::CorrectionOriginal).await;
    }

    /// A real standalone fresh-loop failure restores its parent on this pane.
    /// Only its private installed receipt can qualify closing old custody.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_refusal_closes_source_after_actual_same_pane_loop_restore() {
        run_completion_handoff(false, None, HandoffSource::FreshLoop).await;
    }

    /// A wrong expected argument to the unchanged lower guard rejects without
    /// binding, rolls back the exact prior snapshot and never installs an ack.
    #[tokio::test(flavor = "current_thread")]
    async fn negative_loop_wrong_turn_rejects_without_ack() {
        run_completion_handoff(false, Some("loop_wrong_turn"), HandoffSource::FreshLoop).await;
    }

    /// Failure at the metadata reset boundary follows the same full snapshot
    /// rollback path; the successful exact restore alone is not an install ack.
    #[tokio::test(flavor = "current_thread")]
    async fn negative_loop_metadata_reset_failure_rolls_back_without_ack() {
        run_completion_handoff(false, Some("loop_metadata_reset"), HandoffSource::FreshLoop).await;
    }

    /// A pre-commit injected error leaves the real cleanup witness untouched,
    /// rolls back binding/metadata and cannot publish installed success.
    #[tokio::test(flavor = "current_thread")]
    async fn negative_loop_cleanup_commit_failure_rolls_back_without_ack() {
        run_completion_handoff(false, Some("loop_cleanup_commit"), HandoffSource::FreshLoop).await;
    }

    /// A failure after actual cleanup commit retains its genuine ack. Duplicate
    /// negative ingress cannot repeat binding or the task consumer.
    #[tokio::test(flavor = "current_thread")]
    async fn negative_loop_postcommit_failure_keeps_ack_without_replay() {
        run_completion_handoff(false, Some("loop_after_commit"), HandoffSource::FreshLoop).await;
    }

    /// Uses identical real admission/completion setup for refusal and acceptance;
    /// the refusal oracle remains evaluated on the frozen pre-drain source.
    async fn run_completion_handoff(
        accept_lease: bool,
        fault: Option<&'static str>,
        source: HandoffSource,
    ) {
        use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

        let root = HandoffFixtureRoot(std::env::temp_dir().join(format!(
            "mez-completion-handoff-fixture-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        )));
        assert!(!root.0.exists());
        std::fs::create_dir(&root.0).unwrap();
        let mut service = RuntimeServiceFixture::new().build();
        let auth_root = root.0.join("auth");
        assert!(
            !auth_root.exists(),
            "setup requires an isolated absent credential root"
        );
        service.set_auth_store(crate::security::auth::AuthStore::new(
            crate::security::auth::AuthPaths::under_config_root(&auth_root),
        ));
        service.replace_config_layers(vec![ConfigLayer {
            name: "runtime-only-lease-refusal".into(), path: None,
            format: ConfigFormat::Toml, scope: ConfigScope::Primary, trusted: true,
            text: "[agents]\ndefault_provider = \"runtime-batch\"\ndefault_model_profile = \"default\"\nshell_mode = \"pane\"\n[providers.runtime-batch]\nkind = \"openai\"\nmodels = [\"test\"]\ndefault_model = \"test\"\n[model_profiles.default]\nprovider = \"runtime-batch\"\nmodel = \"test\"\n".into(),
        }]).unwrap();
        let primary = service
            .attach_primary("primary", true, Size::new(120, 32).unwrap(), 120)
            .unwrap();
        if matches!(
            source,
            HandoffSource::Ephemeral | HandoffSource::CorrectionOriginal | HandoffSource::FreshLoop
        ) {
            let transcripts = root.0.join("transcripts");
            std::fs::create_dir(&transcripts).unwrap();
            service.set_agent_transcript_store(
                crate::storage::transcript::AgentTranscriptStore::new(transcripts),
            );
        }
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        if source == HandoffSource::Ephemeral {
            service
                .agent_shell_store_mut()
                .bind_ephemeral_conversation_with_lineage("%1", "ephemeral-pressure", 0, None)
                .unwrap();
        }
        if matches!(
            fault,
            Some(
                "pressure_ceiling"
                    | "pressure_slot_reuse"
                    | "pressure_overflow_recovery"
                    | "pressure_driver_overflow"
                    | "pressure_driver_permanent_failure"
                    | "pressure_pane_close"
                    | "pressure_pane_cleanup_failure"
                    | "pressure_pane_pending_output"
                    | "pressure_pane_command_pipe"
            )
        ) {
            Box::pin(check_pressure_ceiling(
                service,
                &primary,
                fault.unwrap(),
                source,
            ))
            .await;
            return;
        }
        let (turn, agent, group, original_execution, original_context, parent_cid) = Box::pin(
            prepare_completion_handoff_source(&mut service, &primary, "%1", source),
        )
        .await;

        if fault == Some("driver_retained_pressure") {
            let service = Box::pin(run_pressed_provider_driver(service, primary, &turn)).await;
            let (execution, context, error) = service
                .original_completion_source_for_tests(&turn.turn_id, &group)
                .expect("the live driver must leave the exact original refusal in custody");
            assert_eq!(execution, original_execution);
            assert!(
                context
                    .chronology()
                    .starts_with(original_context.chronology())
            );
            assert!(
                error
                    .unwrap()
                    .message()
                    .starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX)
            );
            return;
        }
        Box::pin(check_completion_handoff(
            service,
            &auth_root,
            &parent_cid,
            turn,
            agent,
            group,
            original_execution,
            original_context,
            accept_lease,
            fault,
            source,
        ))
        .await;
    }

    async fn prepare_completion_handoff_source(
        service: &mut RuntimeSessionService,
        primary: &mez_core::ids::ClientId,
        pane_id: &str,
        source: HandoffSource,
    ) -> (
        mez_agent::AgentTurnRecord,
        AgentId,
        String,
        AgentTurnExecution,
        mez_agent::AgentContext,
        String,
    ) {
        // Use the real visible prompt entry point. Its display ACK is not
        // evidence of admission: assert the actual pending/ledger binding.
        let parent_cid = service
            .agent_shell_store()
            .get(pane_id)
            .unwrap()
            .session_id
            .clone();
        let prompt = if source == HandoffSource::FreshLoop {
            "/loop --new --limit 1 retain original completion evidence"
        } else {
            "retain original RuntimeOnly results"
        };
        let _ack = service
            .execute_agent_shell_command(primary, prompt)
            .unwrap();
        let pending = service.pending_agent_provider_tasks();
        assert_eq!(
            pending.len(),
            1,
            "setup: prompt must admit exactly one real provider task"
        );
        let task = &pending[0];
        let turn = service
            .agent_turn_ledger()
            .turn(&task.turn_id)
            .unwrap()
            .clone();
        assert_eq!(turn.state, AgentTurnState::Running);
        assert_eq!(turn.pane_id, pane_id);
        assert_eq!(turn.agent_id, task.agent_id);
        let session = service.agent_shell_store().get(pane_id).unwrap();
        assert_eq!(session.session_id, turn.conversation_id);
        if source == HandoffSource::FreshLoop {
            assert!(session.ephemeral);
            assert_ne!(
                turn.conversation_id, parent_cid,
                "setup requires a real fresh-loop iteration"
            );
        }
        assert_eq!(
            session.running_turn_id.as_deref(),
            Some(turn.turn_id.as_str())
        );
        assert!(service.agent_provider_task_is_pending(&turn.turn_id));
        assert!(!service.agent_provider_task_is_claimed(&turn.turn_id));
        let agent = AgentId::opaque(turn.agent_id.clone()).unwrap();
        service.remove_pending_agent_provider_task(&turn.turn_id);
        let actions: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|id| AgentAction {
                id: id.into(),
                payload: AgentActionPayload::FetchUrl {
                    url: format!("https://example.test/runtime-only-{id}"),
                    format: None,
                    max_bytes: None,
                },
            })
            .collect();
        let execution = AgentTurnExecution {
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
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                available_mcp_tools: Vec::new(),
                memory_actions_enabled: false,
                issue_actions_enabled: true,
                interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
                allowed_actions: mez_agent::AllowedActionSet::capability_decision(),
                messages: vec![mez_agent::ModelMessage {
                    role: mez_agent::ModelMessageRole::User,
                    source: mez_agent::ContextSourceKind::UserInstruction,
                    placement: mez_agent::ContextPlacement::ConversationAppend,
                    content: "retain original RuntimeOnly results".into(),
                }]
                .into(),
            },
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".into(),
                model: "test".into(),
                raw_text: "synthetic completed-group source".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "inert ordinary continuation custody".into(),
                    actions: actions.clone(),
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
            action_results: actions
                .iter()
                .map(|action| {
                    ActionResult::running(
                        &turn,
                        action,
                        vec!["awaiting synthetic external completion".into()],
                        None,
                    )
                })
                .collect(),
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        };
        service
            .apply_agent_provider_completed_event(&agent, &turn.turn_id, execution)
            .await
            .unwrap();
        let mut expected_results = Vec::new();
        for action in &actions {
            let dispatch = service
                .claim_approved_external_action(&turn.turn_id, &action.id)
                .unwrap()
                .expect("fixture must claim its real serialized external attempt");
            let result = if matches!(
                source,
                HandoffSource::CorrectionRuntimeOnly | HandoffSource::CorrectionOriginal
            ) && action.id == "second"
            {
                ActionResult::failed(
                    &turn,
                    action,
                    mez_agent::ActionStatus::Failed,
                    "fixture_shared_failure",
                    "F668_RUNTIME_ONLY_ORIGINAL_second correction",
                )
                .unwrap()
            } else {
                ActionResult::succeeded(
                    &turn,
                    action,
                    vec![format!("F668_RUNTIME_ONLY_ORIGINAL_{}", action.id)],
                    None,
                )
            };
            expected_results.push(result.clone());
            assert!(
                service
                    .complete_approved_external_action(RuntimeApprovedExternalActionOutcome {
                        turn_id: turn.turn_id.clone(),
                        action_id: action.id.clone(),
                        attempt: dispatch.attempt,
                        result: Ok(result),
                        mcp_transport: None,
                    })
                    .unwrap()
            );
        }
        service.retry_completion_publications();
        assert!(
            service.agent_provider_task_is_pending(&turn.turn_id),
            "setup: completed G1 must queue ordinary continuation"
        );
        assert!(
            service
                .ready_agent_provider_turn(&agent, &turn.turn_id)
                .unwrap()
                .is_some(),
            "setup: continuation must be genuinely ready"
        );
        let (policy, group) = service
            .completion_source_group_for_tests(&turn.turn_id)
            .expect("setup requires an actually admitted original completion group");
        let expected_policy = match source {
            HandoffSource::CorrectionOriginal => "original",
            HandoffSource::Ephemeral | HandoffSource::FreshLoop => "ephemeral",
            _ => "runtime_only",
        };
        assert_eq!(policy, expected_policy);
        if matches!(
            source,
            HandoffSource::CorrectionRuntimeOnly | HandoffSource::CorrectionOriginal
        ) {
            assert!(
                service.agent_turn_executions().get(&turn.turn_id).is_none(),
                "setup must exercise actual correction transfer and legacy live-slot removal"
            );
        }
        let (original_execution, original_context, original_error) = service
            .original_completion_source_for_tests(&turn.turn_id, &group)
            .expect("setup: exact G1 result AND context must exist before claiming");
        assert_eq!(original_execution.action_results, expected_results);
        if matches!(
            source,
            HandoffSource::CorrectionRuntimeOnly | HandoffSource::CorrectionOriginal
        ) {
            assert_eq!(
                original_execution.terminal_state,
                AgentTurnState::Failed,
                "retain the original failed source, not the local Running feedback copy"
            );
        }
        assert!(original_error.is_none());
        assert!(original_context.chronology().iter().any(|event| {
            event
                .execution_group_id()
                .is_some_and(|owner| owner.as_str() == group)
                && event
                    .block()
                    .content
                    .contains("F668_RUNTIME_ONLY_ORIGINAL_")
        }));
        (
            turn,
            agent,
            group,
            original_execution,
            original_context,
            parent_cid,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "fixture carries frozen original claim evidence"
    )]
    async fn check_completion_handoff(
        service: RuntimeSessionService,
        auth_root: &std::path::Path,
        parent_cid: &str,
        turn: mez_agent::AgentTurnRecord,
        agent: AgentId,
        group: String,
        original_execution: AgentTurnExecution,
        original_context: mez_agent::AgentContext,
        accept_lease: bool,
        fault: Option<&'static str>,
        source: HandoffSource,
    ) {
        let parent_metadata_before_claim = if source == HandoffSource::FreshLoop {
            Some(
                service
                    .loop_parent_metadata_for_tests(&turn.turn_id)
                    .expect("actual private loop parent metadata"),
            )
        } else {
            None
        };

        let mut actor = AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default())
            .unwrap()
            .1;
        // Execute the SAME preparation request and worker-side preparation as
        // the public handle, without starting a provider or the actor run loop.
        let (reply, receive) = tokio::sync::oneshot::channel();
        actor
            .handle_request(
                super::super::AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                    agent_id: agent.clone(),
                    turn_id: turn.turn_id.clone(),
                    reply,
                },
            )
            .await;
        let work = receive
            .await
            .unwrap()
            .unwrap()
            .expect("setup: real preparation request must return work");
        assert!(
            work.mcp_plans.is_empty(),
            "setup must not execute MCP discovery"
        );
        assert_eq!(
            work.provider_auth_refresh_profiles,
            vec!["runtime-batch".to_string()]
        );
        // Actual preparation retains its selected identity. Absent metadata
        // returns Ok(false) at auth/store.rs before secret lookup or refresh
        // transport; do not clear profiles or manufacture a preparation result.
        assert!(
            work.auth_store
                .as_ref()
                .expect("setup auth store")
                .read_metadata_for_provider("runtime-batch")
                .unwrap()
                .is_none()
        );
        assert!(!auth_root.exists());
        assert!(
            work.accounting_projects.is_none(),
            "setup must not run an accounting preparation worker"
        );
        let preparation = RuntimeSessionService::execute_agent_provider_preparation(work).await;
        assert!(
            preparation.provider_refresh_error.is_none(),
            "setup: preparation failure is NOT the custody regression"
        );
        assert!(preparation.mcp.is_empty());
        assert!(preparation.accounting_projects.is_none());
        assert!(
            !auth_root.exists(),
            "inert preparation must not create credential state"
        );
        // Drain setup effects through the normal adapter API without executing
        // them. No worker has received a dispatch and no claim timer may exist.
        let (reply, receive) = tokio::sync::oneshot::channel();
        actor
            .handle_request(super::super::AsyncRuntimeRequest::DrainRuntimeSideEffects {
                limit: 1024,
                reply,
            })
            .await;
        let setup_effects = receive.await.unwrap().unwrap();
        assert!(!setup_effects.iter().any(|effect| matches!(effect,
            RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == RuntimeTimerKind::ProviderClaim)));
        assert!(actor.service.agent_provider_task_is_pending(&turn.turn_id));
        assert!(!actor.service.agent_provider_task_is_claimed(&turn.turn_id));
        let pressure_consumer_fault = fault == Some("retained_pressure_task_consumer");
        let consumer_fault = pressure_consumer_fault || fault == Some("task_consumer");
        let pressure = pressure_consumer_fault || fault == Some("retained_pressure");
        let admitted_lease = pressure || fault == Some("after_lease");
        let mut expected_inputs = Vec::new();
        if pressure {
            actor.side_effect_buffer = 1;
            for index in 0..actor.committed_side_effect_overshoot() + 3 {
                let bytes = format!("retained-after-lease-{index}").into_bytes();
                expected_inputs.push(bytes.clone());
                actor.service.queue_deferred_pane_input_for_tests(
                    RuntimeSideEffect::WritePaneInput {
                        pane_id: "%1".into(),
                        bytes,
                    },
                );
            }
            if pressure_consumer_fault {
                actor
                    .service
                    .set_provider_handoff_fault_for_tests("task_consumer");
            }
        } else if let Some(fault) = fault {
            actor.service.set_provider_handoff_fault_for_tests(fault);
        }
        if !accept_lease && !admitted_lease {
            actor.side_effect_buffer = 1;
            actor
                .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: agent.clone(),
                    turn_id: "unrelated-retained-work".into(),
                }])
                .unwrap();
        }
        let (reply, receive) = tokio::sync::oneshot::channel();
        actor
            .handle_request(
                super::super::AsyncRuntimeRequest::ClaimConfiguredAgentProviderTask {
                    agent_id: agent.clone(),
                    turn_id: turn.turn_id.clone(),
                    preparation,
                    reply,
                },
            )
            .await;
        let refusal = receive.await.unwrap();
        let retained_after_claim = actor.service.deferred_service_dispatches_pending();
        // Freeze the immediate post-Claim facts BEFORE drain can reconcile
        // pending work and BEFORE teardown. Missing custody stays an Option
        // until the legal refusal/conservation preconditions have been checked.
        let source_after_claim = actor
            .service
            .original_completion_source_for_tests(&turn.turn_id, &group);
        let lease_error_after_claim = actor.service.provider_lease_refusal_for_tests().cloned();
        let generation_after_claim = actor.timers.next_provider_claim_generation;
        let timer_after_claim = actor.timers.provider_claim.get(&turn.turn_id).cloned();
        let claimed_after_claim = actor.service.agent_provider_task_is_claimed(&turn.turn_id);
        let pending_after_claim = actor.service.agent_provider_task_is_pending(&turn.turn_id);
        let accounting_after_claim = actor
            .service
            .provider_refusal_accounting_for_tests(&turn.turn_id, generation_after_claim);
        let ledger_after_claim = actor
            .service
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .map(|turn| turn.state);
        let critical_after_claim = actor.service.ensure_completion_admission_open().err();
        let external_after_claim = actor.service.pending_approved_external_actions();
        let shell_after_claim = actor.service.agent_shell_store().get("%1").cloned();
        let shell_cid_after_claim = shell_after_claim
            .as_ref()
            .map(|session| session.session_id.clone());
        let loop_ack_after_claim = actor
            .service
            .provider_loop_restore_ack_for_tests(&turn.turn_id, &group);
        let loop_facts_after_claim = actor
            .service
            .provider_loop_restore_facts_for_tests(&turn.turn_id, &group);
        let phases_after_claim = actor
            .service
            .provider_refusal_test_facts(&turn.turn_id, &group);
        let loop_fault = source == HandoffSource::FreshLoop && fault.is_some();
        let duplicate_after_claim = if consumer_fault || source == HandoffSource::FreshLoop {
            let duplicate = actor.service.fail_configured_agent_provider_task(
                &turn.turn_id,
                &MezError::invalid_state("duplicate refusal must not replace primary"),
            );
            let after_duplicate = actor
                .service
                .original_completion_source_for_tests(&turn.turn_id, &group);
            let phases = actor
                .service
                .provider_refusal_test_facts(&turn.turn_id, &group);
            let loop_facts = actor
                .service
                .provider_loop_restore_facts_for_tests(&turn.turn_id, &group);
            Some((duplicate, after_duplicate, phases, loop_facts))
        } else {
            None
        };

        // The acceptance control attempts another REAL preparation request,
        // after freezing first-claim facts. It does not fabricate a second claim.
        let repeat_preparation = if accept_lease {
            let (reply, receive) = tokio::sync::oneshot::channel();
            actor
                .handle_request(
                    super::super::AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                        agent_id: agent.clone(),
                        turn_id: turn.turn_id.clone(),
                        reply,
                    },
                )
                .await;
            Some(receive.await)
        } else {
            None
        };

        // Use the supported combined drain: provider dispatch lives in its
        // dedicated route, not the raw side_effects deque. Never execute it.
        let (reply, receive) = tokio::sync::oneshot::channel();
        actor
            .handle_request(super::super::AsyncRuntimeRequest::DrainRuntimeSideEffects {
                limit: 1024,
                reply,
            })
            .await;
        let mut queued = receive.await.unwrap().unwrap();
        if pressure {
            for _ in 0..=expected_inputs.len() {
                let batch = actor.drain_runtime_side_effects(1024).unwrap();
                if batch.is_empty() {
                    break;
                }
                queued.extend(batch);
            }
        }
        if fault == Some("retained_pressure") {
            let key = timer_after_claim.clone().expect("admitted original lease");
            for _ in 0..2 {
                let transition = actor
                    .apply_runtime_timer_event(crate::runtime::TimerEvent {
                        key: key.clone(),
                        now_ms: u64::MAX,
                    })
                    .unwrap();
                assert!(!transition.applied);
                assert!(transition.side_effects.is_empty());
            }
            assert!(!actor.service.agent_provider_task_is_owned(&turn.turn_id));
            assert!(actor.service.ensure_completion_admission_open().is_ok());
            assert_eq!(
                actor
                    .service
                    .original_completion_source_for_tests(&turn.turn_id, &group)
                    .map(|(execution, context, error)| {
                        (execution, context, error.map(|error| error.to_string()))
                    }),
                source_after_claim
                    .as_ref()
                    .map(|(execution, context, error)| {
                        (
                            execution.clone(),
                            context.clone(),
                            error.as_ref().map(ToString::to_string),
                        )
                    })
            );
        }
        // Shutdown is handled by the actor's synchronous message boundary, not
        // handle_request. Settle this workerless fixture before any expected
        // assertion failure; teardown must not replace the frozen evidence.
        let (reply, receive) = tokio::sync::oneshot::channel();
        let shutdown_requested =
            actor.dispatch_message_request(super::super::AsyncRuntimeRequest::Shutdown { reply });
        let shutdown = receive.await;
        drop(actor);

        assert!(shutdown_requested);
        assert!(
            shutdown.unwrap().is_ok(),
            "fixture shutdown must settle before the custody oracle"
        );
        if accept_lease {
            assert_eq!(generation_after_claim, 1);
            assert!(claimed_after_claim && !pending_after_claim);
            assert!(timer_after_claim.is_some());
            assert!(
                source_after_claim.is_none(),
                "accepted handoff must release its exact original group"
            );
            assert!(lease_error_after_claim.is_none());
            assert!(accounting_after_claim.is_some());
            assert!(external_after_claim.is_empty());
            assert_eq!(
                queued
                    .iter()
                    .filter(|effect| matches!(effect,
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::ProviderClaim && key.owner_id == turn.turn_id))
                    .count(),
                1
            );
            assert!(
                repeat_preparation.unwrap().unwrap().unwrap().is_none(),
                "claimed work must not prepare/renew a duplicate dispatch"
            );
            let dispatch = refusal
                .unwrap()
                .expect("actual admitted continuation dispatch");
            assert_eq!(dispatch.claim_generation, 1);
            assert!(
                dispatch
                    .context
                    .durable()
                    .chronology()
                    .starts_with(original_context.chronology())
            );
            return;
        }
        assert!(
            !matches!(&refusal, Ok(Some(_))),
            "admission must withhold the worker dispatch"
        );
        assert_eq!(
            generation_after_claim, 1,
            "setup: request must reach actual provisional claim recording"
        );
        assert_eq!(timer_after_claim.is_some(), admitted_lease);
        assert!(!claimed_after_claim);
        if !admitted_lease {
            assert!(queued.iter().any(|effect| matches!(effect,
            RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } if turn_id == "unrelated-retained-work")));
        }
        assert_eq!(
            queued
                .iter()
                .filter(|effect| matches!(effect,
            RuntimeSideEffect::ScheduleTimer { key, .. }
                if key.kind == RuntimeTimerKind::ProviderClaim && key.owner_id == turn.turn_id))
                .count(),
            usize::from(admitted_lease)
        );
        let (issued_turn, issued_provider, issued_model, _issued_origin) = accounting_after_claim
            .expect("setup: provisional claim must retain its actual issued accounting owner");
        assert_eq!(issued_turn, turn);
        assert_eq!(issued_provider, "runtime-batch");
        assert_eq!(issued_model, "test");
        let (refused_turn, refused_generation, refused_error) = lease_error_after_claim.expect(
            "setup: must observe actual timer refusal, not a source-stage/claim-precondition error",
        );
        assert_eq!(refused_turn, turn.turn_id);
        assert_eq!(refused_generation, generation_after_claim);
        assert_eq!(
            refused_error.kind(),
            MezError::invalid_state("type oracle").kind()
        );
        if fault == Some("after_lease") {
            assert_eq!(
                refused_error.message(),
                "injected post-lease provider queue failure"
            );
        } else {
            assert!(
                refused_error
                    .message()
                    .starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX)
            );
        }
        let terminal = ledger_after_claim.is_some_and(|state| {
            matches!(state, AgentTurnState::Failed | AgentTurnState::Interrupted)
        });
        assert!(
            terminal || critical_after_claim.is_some(),
            "nonterminal refusal needs the existing bounded retained-failure owner, not an unleased runnable claim"
        );
        assert!(!pending_after_claim);
        assert!(external_after_claim.is_empty());
        if pressure {
            assert!(
                retained_after_claim,
                "actual accepted inputs must exceed capacity"
            );
            let phases = phases_after_claim.as_ref().map(|phase| {
                (
                    phase.task_accepted,
                    phase.scheduler_accepted,
                    phase.settlement_terminal,
                )
            });
            if pressure_consumer_fault {
                assert_eq!(
                    critical_after_claim.as_ref().unwrap().message(),
                    "injected required refusal context consumer failure",
                    "the separate required failure, not pressure alone, must set the fence"
                );
                assert_eq!(
                    refusal.as_ref().unwrap_err().message(),
                    refused_error.message(),
                    "the claim must report the original refusal, not the cleanup error"
                );
            } else {
                assert!(
                    terminal && critical_after_claim.is_none(),
                    "ledger={ledger_after_claim:?}; admission={critical_after_claim:?}; reply={refusal:?}; phases={phases:?}"
                );
                assert!(
                    matches!(refusal, Ok(None)),
                    "settled pressure escaped as a service error: {refusal:?}"
                );
            }
            let observed = queued
                .iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::WritePaneInput { bytes, .. } => Some(bytes.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(observed, expected_inputs);
        }
        if source == HandoffSource::FreshLoop {
            // Diagnostic only: these values were frozen immediately after
            // Claim. Never recapture actor/pane/root state after drain/teardown
            // or print execution/context/private payloads to explain this cut.
            let phase_facts = phases_after_claim.as_ref().map(|phase| {
                (
                    phase.task_entered,
                    phase.task_accepted,
                    phase.scheduler_accepted,
                    phase.settlement_terminal,
                )
            });
            let secondary_facts = phases_after_claim
                .as_ref()
                .map(|phase| {
                    phase
                        .secondary
                        .iter()
                        .map(|error| (error.kind(), error.message()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let rolled_back = matches!(
                fault,
                Some("loop_wrong_turn" | "loop_metadata_reset" | "loop_cleanup_commit")
            );
            let expected_cid = if rolled_back {
                turn.conversation_id.as_str()
            } else {
                parent_cid
            };
            assert_eq!(
                shell_cid_after_claim.as_deref(),
                Some(expected_cid),
                "F668_LOOP_PHASE frozen_post_claim ledger={ledger_after_claim:?} ack={loop_ack_after_claim} source_present={} task_entered/task_accepted/scheduler_accepted/settlement_terminal={phase_facts:?} secondary_kind_message={secondary_facts:?}",
                source_after_claim.is_some()
            );
            let facts = loop_facts_after_claim
                .as_ref()
                .expect("real sealed loop receipt observations");
            assert_eq!(facts.bind_attempts, 1);
            assert_eq!(facts.ack, !rolled_back);
            assert_eq!(loop_ack_after_claim, facts.ack);
            if rolled_back {
                assert_eq!(
                    facts.rollback_equal,
                    Some(true),
                    "actual full previous snapshot must be restored"
                );
                if fault == Some("loop_cleanup_commit") {
                    assert_eq!(facts.metadata_only, Some(true));
                    assert_eq!(facts.unacked_parent_rejected, Some(true));
                } else {
                    assert!(facts.metadata_only.is_none());
                }
                assert!(facts.foreign_snapshot_rejected.is_none());
            } else {
                assert!(facts.rollback_equal.is_none());
                assert_eq!(
                    facts.metadata_only,
                    Some(true),
                    "actual restore/reset differs only in generic metadata fields"
                );
                assert_eq!(facts.unacked_parent_rejected, Some(true));
                assert_eq!(facts.foreign_snapshot_rejected, Some(true));
                assert_eq!(facts.foreign_scope_rejected, Some(true));
            }
            let shell = shell_after_claim
                .as_ref()
                .expect("same-pane restored or rolled-back shell");
            if fault.is_none() {
                assert!(
                    shell.running_turn_id.is_none(),
                    "normal finish must clear the old turn, never a manual clear"
                );
                let (_, _, after_phases, after_loop) = duplicate_after_claim.as_ref().unwrap();
                assert_eq!(after_loop.as_ref().unwrap().bind_attempts, 1);
                let before = phases_after_claim.as_ref().unwrap();
                let after = after_phases.as_ref().unwrap();
                assert_eq!(after.consumer_entries, before.consumer_entries);
                assert!(
                    after.task_accepted && after.scheduler_accepted && after.settlement_terminal
                );
                let (allowed, name) = parent_metadata_before_claim.as_ref().unwrap();
                assert!(
                    shell.allowed_actions.as_ref() == Some(allowed),
                    "existing caller restores frozen parent catalog only"
                );
                if name.is_some() {
                    assert!(shell.display_name.as_ref() == name.as_ref());
                }
            } else {
                assert_eq!(
                    shell.running_turn_id.as_deref(),
                    Some(turn.turn_id.as_str()),
                    "failed consumer remains owned, not manually cleared"
                );
            }
        }
        let phases = phases_after_claim.expect("exact negative phase owner");
        assert_eq!(phases.retained_suffix, pressure);
        if consumer_fault {
            assert!(phases.live_before && phases.live_after && phases.task_entered);
            assert_eq!(phases.consumer_entries, 1);
            assert!(phases.secondary.iter().any(
                |error| error.message() == "injected required refusal context consumer failure"
            ));
            assert!(!phases.secondary.iter().any(|error| error.message()
                == "nested refusal capture lost the original live consumer context"));
            let (duplicate, after_duplicate, after_phases, _) = duplicate_after_claim.unwrap();
            assert!(
                duplicate.is_err(),
                "entered refusal is retained, not replayed"
            );
            assert_eq!(after_phases.unwrap().consumer_entries, 1);
            assert_eq!(
                after_duplicate.as_ref().map(|source| &source.0),
                source_after_claim.as_ref().map(|source| &source.0)
            );
            assert_eq!(
                after_duplicate.as_ref().map(|source| &source.1),
                source_after_claim.as_ref().map(|source| &source.1)
            );
        } else if loop_fault {
            assert_eq!(ledger_after_claim, Some(AgentTurnState::Running));
            assert!(critical_after_claim.is_some() && phases.task_entered && !phases.task_accepted);
            assert!(!phases.scheduler_accepted && !phases.settlement_terminal);
            let expected_secondary = match fault.unwrap() {
                "loop_wrong_turn" => "cannot restore a running conversation for a different turn",
                "loop_metadata_reset" => "injected negative loop metadata reset failure",
                "loop_cleanup_commit" => "injected negative loop cleanup commit failure",
                "loop_after_commit" => "injected negative loop postcommit failure",
                _ => panic!("unknown isolated loop fault"),
            };
            assert!(
                phases
                    .secondary
                    .iter()
                    .any(|error| error.message() == expected_secondary)
            );
            let (duplicate, after_duplicate, _, after_loop) = duplicate_after_claim.unwrap();
            assert!(duplicate.is_err());
            assert_eq!(
                after_loop.unwrap().bind_attempts,
                1,
                "duplicate ingress must not re-enter binding"
            );
            assert_eq!(
                after_duplicate.as_ref().map(|source| &source.0),
                source_after_claim.as_ref().map(|source| &source.0)
            );
            assert_eq!(
                after_duplicate.as_ref().map(|source| &source.1),
                source_after_claim.as_ref().map(|source| &source.1)
            );
        } else {
            assert_eq!(ledger_after_claim, Some(AgentTurnState::Failed));
            assert!(
                phases.task_accepted && phases.scheduler_accepted && phases.settlement_terminal,
                "healthy negative bookkeeping must finish its actual terminal milestones before reporting settlement"
            );
        }

        // Desired oracle uses only the frozen immediate-post-Claim source.
        // Drain/shutdown cannot heal, erase or substitute its custody result.
        let (retained_execution, retained_context, primary) = source_after_claim
            .expect("F668_CUSTODY: exact original RuntimeOnly G1 result and context lost at undispatched lease refusal");
        assert_eq!(
            retained_execution, original_execution,
            "original canonical result/request must not become provider-error source"
        );
        assert!(
            retained_context
                .chronology()
                .starts_with(original_context.chronology()),
            "original canonical context events and metadata must remain owned in order"
        );
        let primary = primary
            .or_else(|| refusal.err())
            .expect("exact typed refusal must remain reported or retained");
        assert_eq!(primary.kind(), refused_error.kind());
        assert_eq!(primary.message(), refused_error.message());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_ceiling_keeps_earlier_refusals() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_ceiling"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_releases_runtime_only_backing_after_pane_close() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_pane_close"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_keeps_backing_after_pane_cleanup_failure() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_pane_cleanup_failure"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_releases_ephemeral_backing_only_after_exact_close() {
        for mode in ["pressure_pane_cleanup_failure", "pressure_pane_close"] {
            Box::pin(run_completion_handoff(
                false,
                Some(mode),
                HandoffSource::Ephemeral,
            ))
            .await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_keeps_backing_with_pending_output_at_close() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_pane_pending_output"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_keeps_backing_with_command_pipe_at_close() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_pane_command_pipe"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_reuses_exactly_one_closed_pane_slot() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_slot_reuse"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_post_lease_pressure_reopens_after_exact_retirement_at_overflow() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_overflow_recovery"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_driver_preserves_queued_sibling_through_refusal_overflow() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_driver_overflow"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_driver_propagates_nonpressure_post_lease_failure() {
        Box::pin(run_completion_handoff(
            false,
            Some("pressure_driver_permanent_failure"),
            HandoffSource::RuntimeOnly,
        ))
        .await;
    }

    /// Each refusal owns a distinct original execution and crosses the real
    /// preparation, lease, and claim boundaries. Drain progress returns queue
    /// space between turns, but is not permission to evict refusal backing.
    async fn check_pressure_ceiling(
        service: RuntimeSessionService,
        primary: &mez_core::ids::ClientId,
        mode: &str,
        source: HandoffSource,
    ) {
        use super::super::AsyncRuntimeRequest;

        let (handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
        let mut retained = Vec::new();
        let driver = matches!(
            mode,
            "pressure_driver_overflow" | "pressure_driver_permanent_failure"
        );
        let (attempts, local_refusals) = match mode {
            "pressure_slot_reuse" => (18, 17),
            "pressure_overflow_recovery" => (18, 16),
            _ if driver => (16, 16),
            "pressure_ceiling" => (17, 16),
            _ => (1, 1),
        };
        let close_generation = match mode {
            "pressure_slot_reuse" => Some(16),
            "pressure_overflow_recovery" => Some(17),
            _ => None,
        };
        let mut pane_id = "%1".to_string();
        let mut retired = None;
        for generation in 1..=attempts {
            let (turn, agent, group, execution, context, _) = Box::pin(
                prepare_completion_handoff_source(&mut actor.service, primary, &pane_id, source),
            )
            .await;
            let (reply, receive) = tokio::sync::oneshot::channel();
            Box::pin(actor.handle_request(
                AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                    agent_id: agent.clone(),
                    turn_id: turn.turn_id.clone(),
                    reply,
                },
            ))
            .await;
            let preparation = RuntimeSessionService::execute_agent_provider_preparation(
                receive
                    .await
                    .unwrap()
                    .unwrap()
                    .expect("original continuation must prepare"),
            )
            .await;
            while !actor.drain_runtime_side_effects(1024).unwrap().is_empty() {}
            actor.side_effect_buffer = 1;
            actor
                .service
                .set_provider_handoff_fault_for_tests("driver_retained_pressure");
            let mut events = handle.event_delivery_watcher();
            events.borrow_and_update();
            let (reply, receive) = tokio::sync::oneshot::channel();
            Box::pin(
                actor.handle_request(AsyncRuntimeRequest::ClaimConfiguredAgentProviderTask {
                    agent_id: agent,
                    turn_id: turn.turn_id.clone(),
                    preparation,
                    reply,
                }),
            )
            .await;
            let reply = receive.await.unwrap();
            let lease = actor.timers.provider_claim[&turn.turn_id].clone();
            assert_eq!(lease.generation, generation);
            assert!(!actor.service.agent_provider_task_is_owned(&turn.turn_id));
            assert_eq!(
                actor
                    .service
                    .agent_turn_ledger()
                    .turn(&turn.turn_id)
                    .unwrap()
                    .state,
                AgentTurnState::Failed
            );
            assert!(
                actor
                    .service
                    .provider_refusal_test_facts(&turn.turn_id, &group)
                    .unwrap()
                    .retained_suffix
            );
            let overflow = if generation <= local_refusals {
                assert!(matches!(reply, Ok(None)), "refusal {generation}: {reply:?}");
                assert!(actor.service.ensure_completion_admission_open().is_ok());
                None
            } else {
                let error = reply.unwrap_err();
                assert!(error.message().starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX));
                assert!(error.is_settled_provider_refusal_overflow());
                assert!(
                    events.has_changed().unwrap(),
                    "settled refusal must wake event observers before any later request"
                );
                let fence = actor
                    .service
                    .ensure_completion_admission_open()
                    .unwrap_err();
                assert_eq!(fence.kind(), error.kind());
                assert_eq!(fence.message(), error.message());
                Some(error)
            };
            while !actor.drain_runtime_side_effects(1024).unwrap().is_empty() {}
            let elapsed = actor
                .apply_runtime_timer_event(crate::runtime::TimerEvent {
                    key: lease,
                    now_ms: u64::MAX,
                })
                .unwrap();
            assert!(!elapsed.applied && elapsed.side_effects.is_empty());
            assert!(!actor.service.agent_provider_task_is_owned(&turn.turn_id));
            if let Some(error) = overflow {
                let fence = actor
                    .service
                    .ensure_completion_admission_open()
                    .unwrap_err();
                assert_eq!(fence.kind(), error.kind());
                assert_eq!(fence.message(), error.message());
            } else {
                assert!(actor.service.ensure_completion_admission_open().is_ok());
            }
            retained.push((turn.turn_id, group, execution, context));
            if (close_generation.is_some() || driver) && generation == 1 {
                let sibling = actor
                    .service
                    .session_mut_for_tests()
                    .split_active_pane(primary, mez_mux::layout::SplitDirection::Vertical)
                    .unwrap();
                pane_id = sibling.to_string();
                actor
                    .service
                    .agent_shell_store_mut()
                    .enter_or_resume(&pane_id)
                    .unwrap();
            }
            if close_generation == Some(generation) {
                let (old_turn, old_group, old_execution, old_context) = retained.remove(0);
                let (actual, backing, _) = actor
                    .service
                    .original_completion_source_for_tests(&old_turn, &old_group)
                    .unwrap();
                assert_eq!(actual, old_execution);
                assert!(backing.chronology().starts_with(old_context.chronology()));
                let result = actor
                    .service
                    .dispatch_runtime_pane_close(
                        primary,
                        r#"{"target":{"pane_id":"%1"},"force":true}"#,
                    )
                    .unwrap();
                let result: serde_json::Value = serde_json::from_str(&result).unwrap();
                assert_eq!(result["closed"], true);
                assert_eq!(result["session_empty"], false);
                assert!(
                    actor
                        .service
                        .original_completion_source_for_tests(&old_turn, &old_group)
                        .is_none()
                );
                assert!(
                    actor.service.ensure_completion_admission_open().is_ok(),
                    "exact retirement must release the capacity hold without replaying the overflow turn"
                );
                if mode == "pressure_overflow_recovery" {
                    assert!(actor.service.pending_agent_provider_tasks().is_empty());
                    assert!(
                        actor
                            .drain_agent_provider_dispatch_side_effects(1024)
                            .unwrap()
                            .is_empty()
                    );
                }
                retired = Some((old_turn, old_group));
            }
        }
        if driver {
            let (old_turn, old_group, _, _) = &retained[0];
            assert!(
                actor
                    .service
                    .original_completion_source_for_tests(old_turn, old_group)
                    .is_some()
            );
            Box::pin(run_overflow_provider_driver(
                actor,
                handle,
                primary,
                &pane_id,
                (old_turn, old_group),
                mode == "pressure_driver_permanent_failure",
            ))
            .await;
            return;
        }
        if close_generation.is_some() {
            let (turn, group) = retired.expect("original pane must close at the ceiling");
            assert!(
                actor
                    .service
                    .original_completion_source_for_tests(&turn, &group)
                    .is_none()
            );
            assert!(!actor.service.agent_provider_task_is_owned(&turn));
            assert_eq!(
                retained.len(),
                usize::try_from(attempts - 1).unwrap(),
                "exactly the closed pane's refusal is retired"
            );
        }
        for (turn, group, execution, context) in retained {
            let (actual, backing, error) = actor
                .service
                .original_completion_source_for_tests(&turn, &group)
                .expect("the ceiling must not evict any earlier refusal");
            assert_eq!(actual, execution);
            assert!(backing.chronology().starts_with(context.chronology()));
            assert!(
                error
                    .unwrap()
                    .message()
                    .starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX)
            );
            if mode == "pressure_pane_cleanup_failure" {
                let failure = MezError::conflict("fixture cleanup refused after layout removal");
                actor
                    .service
                    .fail_pane_retention_entry_for_tests("pane_cleanup", failure.clone());
                let params = r#"{"target":{"pane_id":"%1"},"force":true}"#;
                let actual = actor
                    .service
                    .dispatch_runtime_pane_close(primary, params)
                    .unwrap_err();
                assert_eq!(actual.kind(), failure.kind());
                assert_eq!(actual.message(), failure.message());
                // Another close finds no layout target; it is not authority to
                // replay cleanup or release the original refusal backing.
                let missing = actor
                    .service
                    .dispatch_runtime_pane_close(primary, params)
                    .unwrap_err();
                assert_eq!(missing.kind(), crate::error::MezErrorKind::NotFound);
                let (kept, kept_context, cause) = actor
                    .service
                    .original_completion_source_for_tests(&turn, &group)
                    .unwrap();
                assert_eq!(kept, execution);
                assert_eq!(kept_context, backing);
                assert!(
                    cause
                        .unwrap()
                        .message()
                        .starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX)
                );
                assert!(actor.service.ensure_completion_admission_open().is_err());
            } else if matches!(
                mode,
                "pressure_pane_close"
                    | "pressure_pane_pending_output"
                    | "pressure_pane_command_pipe"
            ) {
                let pending_output = mode == "pressure_pane_pending_output";
                let command_pipe = mode == "pressure_pane_command_pipe";
                if command_pipe {
                    actor
                        .service
                        .start_command_pane_pipe("%1".into(), "cat >/dev/null".into())
                        .unwrap();
                }
                if pending_output {
                    let action = &execution.response.action_batch.as_ref().unwrap().actions[0];
                    actor
                        .service
                        .queue_ordered_provider_transaction_command(
                            "%1",
                            &execution,
                            action,
                            "queued fixture output",
                            "close-control",
                        )
                        .unwrap();
                    assert!(
                        actor
                            .service
                            .completion_settlement_publication_pending(&turn)
                    );
                }
                let result = actor
                    .service
                    .dispatch_runtime_pane_close(
                        primary,
                        r#"{"target":{"pane_id":"%1"},"force":true}"#,
                    )
                    .unwrap();
                let result: serde_json::Value = serde_json::from_str(&result).unwrap();
                assert_eq!(result["closed"], true);
                assert_eq!(result["session_empty"], true);
                assert!(actor.service.agent_shell_store().get("%1").is_none());
                assert!(actor.service.ensure_completion_admission_open().is_ok());
                assert!(
                    !actor
                        .service
                        .completion_settlement_publication_pending(&turn)
                );
                let retained = actor
                    .service
                    .original_completion_source_for_tests(&turn, &group);
                if pending_output || command_pipe {
                    let (kept, kept_context, cause) =
                        retained.expect("close is not a publication or worker completion receipt");
                    assert_eq!(kept, execution);
                    assert_eq!(kept_context, backing);
                    assert!(
                        cause
                            .unwrap()
                            .message()
                            .starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX)
                    );
                } else {
                    assert!(
                        retained.is_none(),
                        "successful outer close must release the original no-save backing"
                    );
                }
            }
        }
    }

    /// Qualifies worker adoption through an actual attachment key and the
    /// rendered row, not just the presence or removal of a dispatch offer.
    async fn check_overflow_browser_refresh(
        handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
        primary: &mez_core::ids::ClientId,
    ) {
        use crate::host::terminal::{
            AttachedTerminalClientStepPlan, TerminalClientLoopAction, TerminalClientLoopConfig,
        };
        use mez_mux::presentation::ClientViewRole;

        let render = || async {
            handle
                .render_client_view(
                    ClientViewRole::Primary,
                    Size::new(120, 32).unwrap(),
                    TerminalClientLoopConfig::default(),
                )
                .await
                .unwrap()
                .unwrap()
                .lines
        };
        let mut events = handle.event_delivery_watcher();
        let before = render().await;
        assert!(
            before.iter().any(|line| line.contains("Issues")),
            "{before:?}"
        );
        assert!(!before.iter().any(|line| line.contains("Closed-witness")));
        let application = handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"r".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(application.forwarded_bytes, 0);
        loop {
            events.borrow_and_update();
            let lines = render().await;
            assert!(
                !lines
                    .iter()
                    .any(|line| line.contains("overlay refresh failed")),
                "{lines:?}"
            );
            if lines.iter().any(|line| line.contains("Closed-witness")) {
                break;
            }
            events.changed().await.unwrap();
        }
    }

    /// The overflow claim and the later inference offer use the real driver.
    /// Seed the preceding refusals on the same actor before starting its loop.
    async fn run_overflow_provider_driver(
        mut actor: AsyncRuntimeSessionActor,
        handle: crate::host::async_runtime::AsyncRuntimeSessionHandle,
        primary: &mez_core::ids::ClientId,
        pane_id: &str,
        oldest: (&str, &str),
        permanent_failure: bool,
    ) {
        use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
        use crate::control::{ControlConnectionState, decode_control_frame, encode_control_body};
        use crate::host::async_runtime::tests::fixtures::{
            async_provider_concurrency_read_http_request,
            async_provider_concurrency_write_chat_content_response,
        };
        use crate::host::async_runtime::{
            AsyncAgentProviderServiceConfig, run_async_agent_provider_service,
        };
        use crate::runtime::RuntimeLifecycleState;
        use std::cell::Cell;
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        actor.service.replace_config_layers(vec![ConfigLayer {
            name: "overflow-loopback".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[issues]\nenabled = true\n[agents]\ndefault_provider = 'runtime-batch'\ndefault_model_profile = 'default'\nshell_mode = 'pane'\n\
                 [providers.runtime-batch]\nkind = 'openai-compatible'\nbase_url = 'http://{address}/v1'\nmodels = ['test']\ndefault_model = 'test'\n\
                 [providers.runtime-batch.options]\nmaap_output = 'structured_json'\nstructured_output = 'json_schema'\n\
                 [model_profiles.default]\nprovider = 'runtime-batch'\nmodel = 'test'\n"
            ),
        }]).unwrap();
        let (turn, agent, group, execution, context, _) =
            Box::pin(prepare_completion_handoff_source(
                &mut actor.service,
                primary,
                pane_id,
                HandoffSource::RuntimeOnly,
            ))
            .await;
        let sibling = actor
            .service
            .session_mut_for_tests()
            .split_active_pane(primary, mez_mux::layout::SplitDirection::Vertical)
            .unwrap();
        actor
            .service
            .agent_shell_store_mut()
            .enter_or_resume(sibling.as_str())
            .unwrap();
        let issue_root = HandoffFixtureRoot(std::env::temp_dir().join(format!(
            "mez-overflow-issue-browser-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        )));
        if !permanent_failure {
            std::fs::create_dir(&issue_root.0).unwrap();
            actor.service.set_config_root(issue_root.0.clone());
            let project = crate::storage::issues::project_key_for_working_directory(
                actor
                    .service
                    .agent_effective_working_directory(sibling.as_str())
                    .unwrap_or_else(|| issue_root.0.clone()),
            );
            let store = crate::storage::issues::IssueStore::under_config_root(&issue_root.0);
            let issue = store
                .add_issue(
                    project.clone(),
                    mez_agent::issues::IssueKind::Defect,
                    "Closed-witness".into(),
                    None,
                    None,
                    1,
                )
                .unwrap();
            store
                .update_issue(
                    project,
                    issue.id,
                    mez_agent::issues::IssueUpdate {
                        state: Some(mez_agent::issues::IssueState::Resolved),
                        ..Default::default()
                    },
                    2,
                )
                .unwrap();
            actor
                .service
                .execute_agent_shell_command(primary, "/show-issues")
                .unwrap();
            assert!(
                actor
                    .service
                    .run_pending_deferred_agent_command_for_tests()
                    .unwrap()
                    .is_some()
            );
        }
        actor
            .service
            .execute_agent_shell_command(primary, "healthy-overflow-sibling")
            .unwrap();
        let sibling_turn = actor
            .service
            .pending_agent_provider_tasks()
            .into_iter()
            .find(|task| task.pane_id == sibling.as_str())
            .unwrap();
        while !actor.drain_runtime_side_effects(1024).unwrap().is_empty() {}
        // Allow close to enqueue its timer even when the sibling, render and
        // fallback timer are queued. The injected input still exceeds the
        // space available after the sibling and the claim lease.
        actor.side_effect_buffer = 4;
        actor
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: agent,
                    turn_id: turn.turn_id.clone(),
                },
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque(sibling_turn.agent_id).unwrap(),
                    turn_id: sibling_turn.turn_id.clone(),
                },
            ])
            .unwrap();
        for expected in [&turn.turn_id, &sibling_turn.turn_id] {
            assert!(actor.side_effect_routes.any_provider(|effect| {
                matches!(effect, RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } if turn_id == expected)
            }));
        }
        // The sibling occupies one slot; the overflow turn must still admit
        // its lease before the fixture injects retained input pressure.
        actor
            .service
            .set_provider_handoff_fault_for_tests(if permanent_failure {
                "after_lease"
            } else {
                "driver_retained_pressure"
            });
        let expected_inputs = actor.committed_side_effect_overshoot() + 3;

        let stop = Cell::new(false);
        let stage = Cell::new("overflow turn refusal");
        let exercise = async {
            let mut events = handle.event_delivery_watcher();
            while handle.agent_turn_is_running(&turn.turn_id).await.unwrap() {
                events.changed().await.unwrap();
            }
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            assert_eq!(
                handle
                    .provider_turn_state_and_ownership_for_tests(&sibling_turn.turn_id)
                    .await
                    .unwrap(),
                (Some(AgentTurnState::Running), (true, false)),
                "the original sibling must remain pending and unclaimed during overflow"
            );
            assert_eq!(
                handle.queued_provider_turns_for_tests().await.unwrap(),
                [sibling_turn.turn_id.as_str()],
                "only the original sibling offer must remain in the inference FIFO"
            );

            stage.set("retained input drain and exact close");
            let mut retained_inputs = Vec::new();
            for _ in 0..8 {
                let effects = handle
                    .drain_pane_io_side_effects(pane_id, 1024)
                    .await
                    .unwrap();
                if effects.is_empty() {
                    break;
                }
                retained_inputs.extend(effects.into_iter().filter_map(|effect| match effect {
                    RuntimeSideEffect::WritePaneInput { bytes, .. } => Some(bytes),
                    _ => None,
                }));
            }
            assert_eq!(retained_inputs.len(), expected_inputs);
            for (index, bytes) in retained_inputs.iter().enumerate() {
                assert_eq!(bytes, format!("driver-retained-{index}").as_bytes());
            }
            // Refill can queue render work and timers as the pane I/O lane
            // frees slots. Make room for close without taking provider offers.
            let _ = handle.drain_render_side_effects(1024).await.unwrap();
            let _ = handle.drain_timer_side_effects(1024).await.unwrap();
            stage.set("record browser refresh while inference is fenced");
            Box::pin(check_overflow_browser_refresh(&handle, primary)).await;
            assert_eq!(
                handle
                    .provider_turn_state_and_ownership_for_tests(&sibling_turn.turn_id)
                    .await
                    .unwrap(),
                (Some(AgentTurnState::Running), (true, false)),
                "queue-space progress alone must not admit the sibling"
            );
            assert_eq!(
                handle.queued_provider_turns_for_tests().await.unwrap(),
                [sibling_turn.turn_id.as_str()],
                "the sibling offer must still be queued before close can regenerate offers"
            );
            stage.set("exact close after browser refresh");
            let close = handle.handle_control_input_for_connection(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"close","method":"pane/close","params":{"target":{"pane_id":"%1"},"force":true,"idempotency_key":"overflow-close"}}"#),
                1024 * 1024,
                ControlConnectionState::trusted_existing_client(primary.clone()),
            ).await.unwrap();
            let (body, _) = decode_control_frame(&close.output, 1024 * 1024).unwrap();
            let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(reply["result"]["closed"], true, "{reply}");

            stage.set("sibling provider request");
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(request.contains("healthy-overflow-sibling"));
            assert!(!request.contains("retain original RuntimeOnly results"));
            async_provider_concurrency_write_chat_content_response(
                &mut stream, "test", r#"{"rationale":"offline overflow control","actions":[{"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":"queued sibling finished"}]}"#,
            ).await;
            stage.set("sibling terminal state");
            while handle
                .agent_turn_is_running(&sibling_turn.turn_id)
                .await
                .unwrap()
            {
                events.changed().await.unwrap();
            }
        };
        let client = async {
            let mut driver = Box::pin(run_async_agent_provider_service(
                &handle,
                AsyncAgentProviderServiceConfig::new(8)
                    .unwrap()
                    .with_idle_interval(Duration::from_secs(30))
                    .unwrap(),
                |_, state| stop.get() || state == RuntimeLifecycleState::Stopping,
            ));
            if permanent_failure {
                let error = driver.await.unwrap_err();
                assert_eq!(
                    error.message(),
                    "injected post-lease provider queue failure"
                );
                assert!(!error.is_settled_provider_refusal_overflow());
                assert_eq!(
                    handle.lifecycle_state().await.unwrap(),
                    RuntimeLifecycleState::Running
                );
                assert_eq!(
                    handle
                        .provider_turn_state_and_ownership_for_tests(&sibling_turn.turn_id)
                        .await
                        .unwrap(),
                    (Some(AgentTurnState::Running), (true, false)),
                );
                handle.shutdown().await.unwrap();
                return;
            }
            tokio::select! {
                result = &mut driver => panic!("driver exited before overflow recovery: {result:?}"),
                () = Box::pin(exercise) => {}
            }
            stage.set("provider driver retirement");
            stop.set(true);
            // The long idle interval rules out fallback polling during recovery.
            // Wake the driver for teardown only, after the sibling is terminal.
            handle.event_delivery_notify.notify_one();
            assert_eq!(driver.await.unwrap().executions, 1);
            stage.set("actor shutdown");
            handle.shutdown().await.unwrap();
        };
        // Keep the actor state machine out of the join's inline future state.
        let actor_run = Box::pin(actor.run());
        let ((), exit) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(Box::pin(client), async move { Box::new(actor_run.await) })
        })
        .await
        .unwrap_or_else(|_| panic!("overflow recovery timed out at {}", stage.get()));
        assert_eq!(
            exit.service
                .original_completion_source_for_tests(oldest.0, oldest.1)
                .is_some(),
            permanent_failure
        );
        if !permanent_failure {
            assert!(exit.service.ensure_completion_admission_open().is_ok());
        }
        assert!(!exit.service.agent_provider_task_is_owned(&turn.turn_id));
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Failed
        );
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(&sibling_turn.turn_id)
                .unwrap()
                .state,
            if permanent_failure {
                AgentTurnState::Running
            } else {
                AgentTurnState::Completed
            }
        );
        let (actual, backing, cause) = exit
            .service
            .original_completion_source_for_tests(&turn.turn_id, &group)
            .unwrap();
        assert_eq!(actual, execution);
        assert!(backing.chronology().starts_with(context.chronology()));
        let cause = cause.unwrap();
        if permanent_failure {
            assert_eq!(
                cause.message(),
                "injected post-lease provider queue failure"
            );
        } else {
            assert!(cause.message().starts_with(SIDE_EFFECT_QUEUE_FULL_PREFIX));
        }
    }

    /// The driver must observe the original claim reply and stay live; the
    /// sibling prompt is submitted only after the ordinary drain frees room.
    async fn run_pressed_provider_driver(
        mut service: crate::runtime::RuntimeSessionService,
        primary: mez_core::ids::ClientId,
        turn: &mez_agent::AgentTurnRecord,
    ) -> Box<crate::runtime::RuntimeSessionService> {
        use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
        use crate::host::async_runtime::tests::fixtures::{
            async_provider_concurrency_read_http_request,
            async_provider_concurrency_write_chat_content_response,
        };
        use crate::host::async_runtime::{
            AsyncAgentProviderServiceConfig, run_async_agent_provider_service,
        };
        use crate::runtime::RuntimeLifecycleState;
        use mez_agent::AgentTurnState;
        use std::cell::Cell;
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "post-lease-loopback".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: format!(
                    "[agents]\ndefault_provider = 'runtime-batch'\ndefault_model_profile = 'default'\nshell_mode = 'pane'\n\
                     [providers.runtime-batch]\nkind = 'openai-compatible'\nbase_url = 'http://{address}/v1'\nmodels = ['test']\ndefault_model = 'test'\n\
                     [providers.runtime-batch.options]\nmaap_output = 'structured_json'\nstructured_output = 'json_schema'\n\
                     [model_profiles.default]\nprovider = 'runtime-batch'\nmodel = 'test'\n"
                ),
            }])
            .unwrap();
        let sibling = service
            .session_mut_for_tests()
            .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume(sibling.as_str())
            .unwrap();
        service.set_provider_handoff_fault_for_tests("driver_retained_pressure");
        let (handle, actor) = AsyncRuntimeSessionActor::new(
            service,
            AsyncRuntimeActorConfig {
                side_effect_buffer: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let expected_inputs = (0..actor.committed_side_effect_overshoot() + 3)
            .map(|index| format!("driver-retained-{index}").into_bytes())
            .collect::<Vec<_>>();
        let stop = Cell::new(false);
        let exercise = async {
            let mut events = handle.event_delivery_watcher();
            assert!(handle.agent_turn_is_running(&turn.turn_id).await.unwrap());
            assert_eq!(
                handle
                    .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentProvider {
                        agent_id: AgentId::opaque(turn.agent_id.clone()).unwrap(),
                        turn_id: turn.turn_id.clone(),
                    }])
                    .await
                    .unwrap(),
                1
            );
            while handle.agent_turn_is_running(&turn.turn_id).await.unwrap() {
                events.changed().await.unwrap();
            }
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            let mut observed = Vec::new();
            let mut lease_count = 0;
            for _ in 0..=expected_inputs.len() {
                let effects = handle.drain_runtime_side_effects(1024).await.unwrap();
                if effects.is_empty() {
                    break;
                }
                for effect in effects {
                    match effect {
                        RuntimeSideEffect::WritePaneInput { pane_id, bytes }
                            if pane_id == turn.pane_id
                                && bytes.starts_with(b"driver-retained-") =>
                        {
                            observed.push(bytes);
                        }
                        RuntimeSideEffect::ScheduleTimer { key, .. }
                            if key.kind == RuntimeTimerKind::ProviderClaim
                                && key.owner_id == turn.turn_id =>
                        {
                            lease_count += 1;
                        }
                        RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } => {
                            panic!(
                                "unexpected provider dispatch before sibling submission: {turn_id}"
                            );
                        }
                        _ => {}
                    }
                }
            }
            assert_eq!(lease_count, 1);
            assert_eq!(observed, expected_inputs);
            handle
                .execute_agent_shell_command(primary.clone(), "healthy-sibling-probe".into())
                .await
                .unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(request.contains("healthy-sibling-probe"));
            assert!(!request.contains("retain original RuntimeOnly results"));
            let content = serde_json::json!({
                "rationale": "offline sibling probe",
                "actions": [{
                    "type": "say", "status": "final",
                    "content_type": "text/plain; charset=utf-8", "text": "sibling finished"
                }]
            });
            async_provider_concurrency_write_chat_content_response(
                &mut stream,
                "test",
                &content.to_string(),
            )
            .await;
            drop(stream);

            let mut cursor = 0;
            loop {
                events.borrow_and_update();
                let batches = handle
                    .event_wakeups_for_client(primary.clone(), "pressure-probe".into(), cursor, 64)
                    .await
                    .unwrap();
                let mut advanced = false;
                for event in batches.into_iter().flat_map(|batch| batch.events) {
                    cursor = cursor.max(event.id);
                    advanced = true;
                    if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.payload)
                        && payload["pane_id"] == sibling.as_str()
                        && payload["state"] == "completed"
                        && payload["agent_prompt_turn"].as_str().is_some()
                    {
                        return;
                    }
                }
                if !advanced {
                    events.changed().await.unwrap();
                }
            }
        };
        let client = async {
            let mut driver = Box::pin(run_async_agent_provider_service(
                &handle,
                AsyncAgentProviderServiceConfig::new(1).unwrap(),
                |_, state| stop.get() || state == RuntimeLifecycleState::Stopping,
            ));
            let mut exercise = Box::pin(exercise);
            tokio::select! {
                result = &mut driver => panic!("provider driver exited before sibling settlement: {result:?}"),
                () = &mut exercise => {}
            }
            // Keep ingress open until driver retirement finishes.
            stop.set(true);
            let report = driver.await.unwrap();
            assert_eq!(report.executions, 1);
            handle.shutdown().await.unwrap();
        };
        let ((), exit) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                Box::pin(client),
                Box::pin(async move { Box::new(actor.run().await) })
            )
        })
        .await
        .expect("post-lease pressure and sibling completion must settle");
        let service = Box::new(exit.service);
        assert!(service.ensure_completion_admission_open().is_ok());
        assert!(!service.agent_provider_task_is_owned(&turn.turn_id));
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Failed
        );
        let sibling_turns = service
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| turn.pane_id == sibling.as_str())
            .collect::<Vec<_>>();
        assert_eq!(sibling_turns.len(), 1);
        assert_eq!(sibling_turns[0].state, AgentTurnState::Completed);
        service
    }

    /// A full non-droppable side-effect queue rejects the mandatory auxiliary
    /// retry timer before dispatch and settles its exact pending owner. It must
    /// not leave a compacting marker or a waiting ordinary turn behind.
    #[tokio::test]
    async fn compaction_transport_retry_admission_settles_on_queue_pressure() {
        let root = HandoffFixtureRoot(std::env::temp_dir().join(format!(
            "mez-compaction-retry-admission-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        )));
        let (mut service, _, turn) = crate::test_support::compaction_source::recovery_source(
            RuntimeServiceFixture::new().build(),
            root.0.clone(),
            &"original source ".repeat(5_000),
            "original completed answer",
            10,
        );
        let profile = service.agent_turn_model_profile(&turn).unwrap().clone();
        assert!(
            service
                .queue_agent_active_turn_compaction(
                    &turn,
                    "provider-context-limit-test".into(),
                    profile,
                    crate::runtime::RuntimeActiveTurnCompactionTrigger::ObservedInputLimit {
                        observed_input_tokens: 40_000,
                        max_input_tokens: 40_000,
                    },
                )
                .unwrap()
        );
        let mut actor = AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default())
            .unwrap()
            .1;
        let task = actor
            .service
            .take_pending_agent_compaction_task("%1")
            .unwrap();
        assert!(task.replay_source.is_some());
        let generation = task.task_generation;
        actor
            .service
            .claim_agent_compaction_task_state("%1", task.clone());
        let (result, _) = crate::test_support::compaction_source::execute_wave(
            &actor.service,
            &task,
            Err(MezError::new(
                crate::error::MezErrorKind::Io,
                "provider HTTP response read failed: unexpected EOF",
            )),
        );
        let transition = actor
            .service
            .apply_agent_compaction_transition(
                crate::test_support::compaction_source::model_result_event(
                    "%1", generation, result,
                ),
            )
            .unwrap();
        let timer = transition.side_effects.into_iter().find(|effect| matches!(effect,
            RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == RuntimeTimerKind::CompactionRetry
        )).unwrap();
        let retry = actor
            .service
            .pending_agent_compaction_task_generation("%1")
            .unwrap();
        // A one-entry queue occupied by an unrelated non-droppable timer.
        actor.side_effect_buffer = 1;
        actor
            .queue_runtime_side_effects(vec![RuntimeSideEffect::ScheduleTimer {
                key: RuntimeTimerKey::new(RuntimeTimerKind::ProviderRetry, "unrelated", 1),
                delay_ms: 10,
            }])
            .unwrap();
        assert!(
            !actor
                .admit_worker_claim_lease(
                    WorkerClaimLease::CompactionRetry {
                        pane_id: "%1",
                        generation: retry,
                    },
                    vec![timer]
                )
                .unwrap()
        );
        assert!(!actor.service.agent_is_compacting("%1"));
        assert!(
            actor
                .service
                .pending_agent_compaction_task_generation("%1")
                .is_none()
        );
        assert_eq!(
            actor.service.agent_turn_ledger().turn(&turn).unwrap().state,
            mez_agent::AgentTurnState::Failed
        );
        assert!(actor.timers.compaction_retry.is_empty());
    }

    /// A stale owner cannot enqueue a timer or settle a replacement claim. The
    /// replacement can still admit its exact positive lease afterward.
    #[tokio::test]
    async fn claim_admission_rejects_stale_owner_without_touching_replacement() {
        let mut actor = claimed_provider_actor();
        let agent = AgentId::opaque("agent-%1").unwrap();
        let old = WorkerClaimLease::Provider {
            agent_id: &agent,
            turn_id: "turn-1",
            generation: 1,
        };
        assert!(!actor.admit_worker_claim_lease(old, Vec::new()).unwrap());
        assert!(
            actor
                .service
                .agent_provider_claim_matches(&agent, "turn-1", 2)
        );
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderClaim, "turn-1", 2);
        assert!(
            actor
                .admit_worker_claim_lease(
                    WorkerClaimLease::Provider {
                        agent_id: &agent,
                        turn_id: "turn-1",
                        generation: 2
                    },
                    vec![RuntimeSideEffect::ScheduleTimer {
                        key: key.clone(),
                        delay_ms: 30_000
                    }],
                )
                .unwrap()
        );
        assert_eq!(actor.timers.provider_claim.get("turn-1"), Some(&key));
    }

    /// Missing, duplicated, zero-delay, and wrong-generation lease effects
    /// fail before dispatch and retire only the exact undispatched claim.
    #[tokio::test]
    async fn claim_admission_rejects_invalid_provider_lease_effects() {
        let agent = AgentId::opaque("agent-%1").unwrap();
        let timer = |generation, delay_ms| RuntimeSideEffect::ScheduleTimer {
            key: RuntimeTimerKey::new(RuntimeTimerKind::ProviderClaim, "turn-1", generation),
            delay_ms,
        };
        for effects in [
            Vec::new(),
            vec![timer(2, 0)],
            vec![timer(1, 30_000)],
            vec![timer(2, 30_000), timer(2, 30_000)],
        ] {
            let mut actor = claimed_provider_actor();
            assert!(
                !actor
                    .admit_worker_claim_lease(
                        WorkerClaimLease::Provider {
                            agent_id: &agent,
                            turn_id: "turn-1",
                            generation: 2
                        },
                        effects,
                    )
                    .unwrap()
            );
            assert!(!actor.service.agent_provider_task_is_owned("turn-1"));
            assert_eq!(
                actor
                    .service
                    .agent_turn_ledger()
                    .turn("turn-1")
                    .unwrap()
                    .state,
                mez_agent::AgentTurnState::Failed
            );
            assert!(actor.timers.provider_claim.is_empty());
        }
    }

    /// Builds one exact undispatched claim without provider or credential I/O.
    fn claimed_provider_actor() -> AsyncRuntimeSessionActor {
        let mut service = RuntimeServiceFixture::new().build();
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service
            .execute_agent_shell_command(&primary, "lease admission")
            .unwrap();
        service
            .record_claimed_agent_provider_generation_for_tests("turn-1", 2)
            .unwrap();
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default())
            .unwrap()
            .1
    }
}
