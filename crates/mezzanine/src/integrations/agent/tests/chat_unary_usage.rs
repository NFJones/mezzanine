//! Unary expense belongs to the physical response, not to accepted output.
//! Exercise the shared transport/observer boundary without provider credentials,
//! processes, sockets, or an on-disk accounting store.

use super::*;
use crate::integrations::agent::provider::{
    AnthropicMessagesProvider, DeepSeekChatCompletionsProvider, ObservedAsyncModelProvider,
    PendingProviderWireObservations, ProviderReportedUsage, ProviderRequestPurpose,
    ProviderWireRequestObserver, observe_and_acknowledge_for_test,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::{future::Future, pin::Pin};

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Transport,
    MissingContent,
    MalformedMaap,
    OutputLimit,
    ProviderError,
    HttpStatus,
    AbsentUsage,
    ZeroUsage,
    PartialUsage,
    PartialInputUsage,
    InvalidUsage,
    InvalidJson,
    MissingMaap,
    Valid,
    ValidAbsentUsage,
    ValidZeroUsage,
    ReasoningAlias,
}

struct UnaryUsageTransport {
    anthropic: bool,
    outcome: Outcome,
    sends: Arc<AtomicUsize>,
}

impl AsyncProviderHttpTransport for UnaryUsageTransport {
    fn send_async<'a>(
        &'a self,
        _: &'a ProviderHttpRequest,
    ) -> Pin<
        Box<dyn Future<Output = mez_agent::ProviderHttpResult<ProviderHttpResponse>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.sends.fetch_add(1, Ordering::SeqCst);
            if matches!(self.outcome, Outcome::Transport) {
                return Err(mez_agent::ProviderHttpError::invalid_state(
                    "fixture transport cutoff",
                ));
            }
            let text = if matches!(
                self.outcome,
                Outcome::Valid | Outcome::ValidAbsentUsage | Outcome::ValidZeroUsage
            ) {
                "{\"rationale\":\"fixture\",\"actions\":[{\"type\":\"say\",\"status\":\"final\",\"content_type\":\"text/plain; charset=utf-8\",\"text\":\"done\"}]}"
            } else if matches!(self.outcome, Outcome::MissingMaap) {
                "plain response without MAAP"
            } else {
                "{not valid MAAP"
            };
            let mut body = if self.anthropic {
                serde_json::json!({"model":"fixture", "content":[{"type":"text","text":text}],
                    "stop_reason":"tool_use", "usage":{"input_tokens":3,
                    "cache_read_input_tokens":5,"cache_creation_input_tokens":3,"output_tokens":7}})
            } else {
                serde_json::json!({"model":"fixture", "choices":[{"index":0,
                    "finish_reason":"stop", "message":{"role":"assistant","content":text}}],
                    "usage":{"prompt_tokens":11,"completion_tokens":7}})
            };
            match self.outcome {
                Outcome::MissingContent => {
                    body.as_object_mut().unwrap().remove(if self.anthropic {
                        "content"
                    } else {
                        "choices"
                    });
                }
                Outcome::ProviderError | Outcome::HttpStatus => {
                    body["error"] =
                        serde_json::json!({"type":"overloaded_error","message":"fixture refusal"});
                }
                Outcome::OutputLimit => {
                    if self.anthropic {
                        body["stop_reason"] = "max_tokens".into();
                    } else {
                        body["choices"][0]["finish_reason"] = "length".into();
                    }
                }
                Outcome::AbsentUsage | Outcome::ValidAbsentUsage => {
                    body.as_object_mut().unwrap().remove("usage");
                }
                Outcome::ZeroUsage | Outcome::ValidZeroUsage => {
                    body["usage"] = if self.anthropic {
                        serde_json::json!({"input_tokens":0,"output_tokens":0})
                    } else {
                        serde_json::json!({"prompt_tokens":0,"completion_tokens":0})
                    };
                }
                Outcome::PartialUsage => {
                    body["usage"] = if self.anthropic {
                        serde_json::json!({"output_tokens":7})
                    } else {
                        serde_json::json!({"completion_tokens":7})
                    };
                }
                Outcome::PartialInputUsage => {
                    body["usage"] = if self.anthropic {
                        serde_json::json!({"input_tokens":11})
                    } else {
                        serde_json::json!({"prompt_tokens":11})
                    };
                }
                Outcome::InvalidUsage => {
                    body["usage"] = serde_json::json!({"input_tokens":-1,
                        "output_tokens":"7", "prompt_tokens":false,
                        "completion_tokens":null, "unknown_counter":11});
                }
                Outcome::ReasoningAlias => {
                    body["usage"]["completion_tokens_details"] =
                        serde_json::json!({"reasoning_tokens":null});
                    body["usage"]["reasoning_tokens"] = 7.into();
                }
                Outcome::MalformedMaap
                | Outcome::Transport
                | Outcome::InvalidJson
                | Outcome::MissingMaap
                | Outcome::Valid => {}
            }
            Ok(ProviderHttpResponse {
                status_code: if matches!(self.outcome, Outcome::HttpStatus) {
                    503
                } else {
                    200
                },
                headers: std::collections::BTreeMap::from([(
                    "content-type".into(),
                    "application/json".into(),
                )]),
                body: if matches!(self.outcome, Outcome::InvalidJson) {
                    "not JSON".into()
                } else {
                    body.to_string()
                },
            })
        })
    }
}

#[tokio::test]
async fn shared_chat_unary_failures_preserve_response_expense() {
    for family in ["openai-compatible", "deepseek", "anthropic"] {
        let request = assemble_model_request(
            &ModelProfile {
                provider: family.into(),
                model: "fixture".into(),
                model_capabilities: Default::default(),
                reasoning_profile: None,
                latency_preference: None,
                multimodal_required: false,
                provider_options: Default::default(),
                safety_tier: None,
            },
            &turn(),
            &AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "fixture".into(),
                content: "inspect unary failure".into(),
            }])
            .unwrap(),
        )
        .unwrap();
        for outcome in [
            Outcome::MissingContent,
            Outcome::MalformedMaap,
            Outcome::OutputLimit,
            Outcome::ProviderError,
            Outcome::HttpStatus,
            Outcome::AbsentUsage,
            Outcome::ZeroUsage,
            Outcome::PartialUsage,
            Outcome::PartialInputUsage,
            Outcome::InvalidUsage,
            Outcome::InvalidJson,
            Outcome::MissingMaap,
            Outcome::Valid,
            Outcome::ValidAbsentUsage,
            Outcome::ValidZeroUsage,
            Outcome::ReasoningAlias,
        ] {
            let sends = Arc::new(AtomicUsize::new(0));
            let transport = UnaryUsageTransport {
                anthropic: family == "anthropic",
                outcome,
                sends: sends.clone(),
            };
            match family {
                "openai-compatible" => {
                    let root = std::env::temp_dir().join(format!(
                        "mez-chat-unary-{}",
                        crate::storage::token_usage::new_token_usage_event_id()
                    ));
                    assert!(!root.exists());
                    let auth =
                        AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
                    let provider =
                        openai_compatible_provider_from_auth_store_with_provider_options(
                            &auth,
                            family,
                            None,
                            &Default::default(),
                            1_000,
                            transport,
                        )
                        .unwrap();
                    assert_unary_expense(provider, &request, family, outcome, sends).await;
                    assert!(!root.exists());
                }
                "deepseek" => {
                    assert_unary_expense(
                        DeepSeekChatCompletionsProvider::without_auth(transport).unwrap(),
                        &request,
                        family,
                        outcome,
                        sends,
                    )
                    .await
                }
                "anthropic" => {
                    assert_unary_expense(
                        AnthropicMessagesProvider::new("fixture-key", transport).unwrap(),
                        &request,
                        family,
                        outcome,
                        sends,
                    )
                    .await
                }
                _ => unreachable!(),
            }
        }
    }
}

async fn assert_unary_expense<P: AsyncModelProvider>(
    provider: P,
    request: &ModelRequest,
    family: &str,
    outcome: Outcome,
    sends: Arc<AtomicUsize>,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let pending = PendingProviderWireObservations::default();
    let reported = Arc::new(Mutex::new(ProviderReportedUsage::default()));
    let observer = ProviderWireRequestObserver::new("fixture-original", "%1", sender)
        .with_pending_observations(pending.clone())
        .with_reported_usage(reported.clone());
    let observed =
        ObservedAsyncModelProvider::new(&provider, &observer, ProviderRequestPurpose::Execution);
    let (result, mut delivered) = observe_and_acknowledge_for_test(
        observed.send_request_async(request),
        &mut receiver,
        &pending,
    )
    .await;
    assert_eq!(
        result.is_ok(),
        matches!(
            outcome,
            Outcome::Valid | Outcome::ValidAbsentUsage | Outcome::ValidZeroUsage
        ) || (family != "deepseek" && matches!(outcome, Outcome::MissingMaap)),
        "{family}/{outcome:?}: {result:?}"
    );
    let present = !matches!(
        outcome,
        Outcome::AbsentUsage
            | Outcome::ValidAbsentUsage
            | Outcome::InvalidUsage
            | Outcome::InvalidJson
    );
    let expected = if !present || matches!(outcome, Outcome::ZeroUsage | Outcome::ValidZeroUsage) {
        (0, 0)
    } else if matches!(outcome, Outcome::PartialUsage) {
        (0, 7)
    } else if matches!(outcome, Outcome::PartialInputUsage) {
        (11, 0)
    } else {
        (11, 7)
    };
    let usage = match &result {
        Ok(response) => response.usage,
        Err(error) => error.provider_incurred_usage(),
    };
    if matches!(outcome, Outcome::ReasoningAlias) {
        assert_eq!(
            usage.reasoning_tokens,
            if family == "deepseek" { 7 } else { 0 }
        );
    }
    assert_eq!(
        (usage.input_tokens, usage.output_tokens),
        expected,
        "{family}/{outcome:?}: {result:?}"
    );
    assert_eq!(delivered.len(), 1);
    let observation = delivered.pop().unwrap();
    assert_eq!(observation.succeeded, result.is_ok());
    assert_eq!(
        observation.usage_presence,
        Some(mez_agent::ModelTokenUsagePresence {
            input: present && !matches!(outcome, Outcome::PartialUsage),
            output: present && !matches!(outcome, Outcome::PartialInputUsage),
        })
    );
    assert_eq!(
        observation.usage.map(|u| (u.input_tokens, u.output_tokens)),
        present.then_some(expected),
        "{family}/{outcome:?}"
    );
    assert_eq!(observation.conversation_id, "fixture-original");
    assert!(pending.is_empty());
    assert!(receiver.try_recv().is_err());
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    let reported = *reported.lock().unwrap();
    assert_eq!(reported.known_observations, u64::from(present));
    assert_eq!(
        (reported.usage.input_tokens, reported.usage.output_tokens),
        expected
    );
}

#[tokio::test]
async fn compatible_action_type_diagnostic_survives_repair_exhaustion() {
    const REJECTED_TEXT: &str = "fixture_rejected_text_8193";
    const REJECTED_KEY: &str = "fixture_rejected_key_8193";
    const MALFORMED_SENDS: usize = 6;

    #[derive(Clone, Default)]
    struct Transport(Arc<Mutex<Vec<serde_json::Value>>>);

    impl AsyncProviderHttpTransport for Transport {
        fn send_async<'a>(
            &'a self,
            request: &'a ProviderHttpRequest,
        ) -> Pin<
            Box<
                dyn Future<Output = mez_agent::ProviderHttpResult<ProviderHttpResponse>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let mut requests = self.0.lock().unwrap();
                let index = requests.len();
                requests.push(serde_json::from_str(&request.body).unwrap());
                assert!(index <= MALFORMED_SENDS, "unexpected extra send");
                let actions = if index < MALFORMED_SENDS {
                    let mut rejected =
                        serde_json::json!({"text": REJECTED_TEXT, (REJECTED_KEY): true});
                    let mut actions = Vec::new();
                    if index % 2 == 1 {
                        actions.push(serde_json::json!({"type":"say", "status":"progress",
                            "content_type":"text/plain; charset=utf-8", "text":"Must not execute"}));
                    }
                    if index == MALFORMED_SENDS - 1 {
                        rejected["type"] = serde_json::json!(false);
                    }
                    actions.push(rejected);
                    actions
                } else {
                    vec![serde_json::json!({"type":"say", "status":"final",
                        "content_type":"text/plain; charset=utf-8", "text":"Repairs exhausted"})]
                };
                let content = serde_json::json!({"rationale":"fixture", "actions":actions});
                Ok(ProviderHttpResponse {
                    status_code: 200,
                    headers: Default::default(),
                    body: serde_json::json!({"model":"fixture", "choices":[{"index":0,
                        "finish_reason":"stop", "message":{"role":"assistant", "content":content.to_string()}}],
                        "usage":{"prompt_tokens":11, "completion_tokens":7}}).to_string(),
                })
            })
        }
    }

    let transport = Transport::default();
    let root = std::env::temp_dir().join(format!(
        "mez-chat-repair-shape-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let auth = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth,
        "openai-compatible",
        None,
        &Default::default(),
        1_000,
        transport.clone(),
    )
    .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let pending = PendingProviderWireObservations::default();
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let mut turn = turn();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&turn.pane_id)
        .unwrap();
    turn.conversation_id = service
        .agent_shell_store()
        .get(&turn.pane_id)
        .unwrap()
        .session_id
        .clone();
    service
        .agent_turn_ledger_mut()
        .start_turn(turn.clone())
        .unwrap();
    let observer = ProviderWireRequestObserver::new(&turn.conversation_id, &turn.pane_id, sender)
        .with_pending_observations(pending.clone());
    let observed =
        ObservedAsyncModelProvider::new(&provider, &observer, ProviderRequestPurpose::Execution);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let runner = AgentTurnRunner {
        provider: &observed,
        model_profile: ModelProfile {
            provider: "openai-compatible".into(),
            model: "fixture".into(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: Default::default(),
            safety_tier: None,
        },
        permissions: &crate::security::permissions::ProductPermissionPlanning::new(
            &policy, &approvals, None,
        ),
        subagent_scope: None,
        subagent_scope_enforcement: &mez_agent::DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
        available_mcp_servers: Vec::new(),
        available_mcp_tools: &[],
        memory_actions_enabled: false,
        issue_actions_enabled: false,
    };
    let mut ledger = AgentTurnLedger::new(false);
    let context = AgentContext::new(vec![ContextBlock {
        source: ContextSourceKind::UserInstruction,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        label: "user".into(),
        content: "Reply to the fixture.".into(),
    }])
    .unwrap();
    let call = runner.run_turn_async(&mut ledger, turn.clone(), context);
    tokio::pin!(call);
    let mut delivered = Vec::new();
    let result = loop {
        tokio::select! {
            result = &mut call => break result,
            observation = receiver.recv() => {
                let observation = observation.unwrap();
                assert!(pending.snapshot().contains(&observation));
                service.apply_provider_wire_request_observation(observation.clone()).unwrap();
                pending.acknowledge(&observation.request_id);
                delivered.push(observation);
            }
        }
    };
    let execution = result.unwrap();
    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    let facts = execution.recovery_facts().unwrap();
    assert_eq!(facts.attempt_limit, 5);
    assert_eq!(facts.repair_calls_started, 5);
    assert_eq!(facts.provider_calls_started, MALFORMED_SENDS);
    assert!(!facts.batch_planned);

    service
        .agent_turn_ledger_mut()
        .finish_turn(&turn.turn_id, AgentTurnState::Failed)
        .unwrap();
    let trace = service.agent_pane_trace_log_text(&turn.pane_id).unwrap();
    assert!(!trace.contains(REJECTED_TEXT));
    assert!(!trace.contains(REJECTED_KEY));
    let requests = transport.0.lock().unwrap();
    assert_eq!(requests.len(), MALFORMED_SENDS + 1); // One final failure-summary call.
    assert_eq!(delivered.len(), requests.len());
    let rows = trace
        .lines()
        .filter(|row| row.contains("provider wire request id="))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), delivered.len());
    let mut ids = std::collections::BTreeSet::new();
    for (index, ((attempt, request), row)) in
        delivered.iter().zip(requests.iter()).zip(rows).enumerate()
    {
        assert!(ids.insert(&attempt.request_id));
        assert_eq!(attempt.conversation_id, turn.conversation_id);
        assert_eq!(attempt.turn_id, turn.turn_id);
        assert_eq!(attempt.attempt_index, 1); // Repairs are distinct logical requests.
        assert!(row.contains(&format!(
            "turn {}: provider wire request id={} attempt=1 ",
            turn.turn_id, attempt.request_id
        )));
        if index > 0 && index < MALFORMED_SENDS {
            assert!(row.contains("interaction=maap_repair "), "{row}");
        }
        assert_eq!(
            attempt
                .usage
                .map(|usage| (usage.input_tokens, usage.output_tokens)),
            Some((11, 7))
        );
        assert_eq!(attempt.action_result_bytes, 0);
        let captured = format!("{attempt:?} {request}");
        assert!(!captured.contains(REJECTED_TEXT));
        assert!(!captured.contains(REJECTED_KEY));
        if index == MALFORMED_SENDS {
            assert!(attempt.succeeded);
            assert!(attempt.action_type_diagnostic.is_none());
            assert!(row.contains("interaction=failure_summary "), "{row}");
            assert!(row.contains("maap_action_type=none "));
            continue;
        }
        assert!(!attempt.succeeded);
        let diagnostic = row
            .split_once("maap_action_type=")
            .unwrap()
            .1
            .split_once(' ')
            .unwrap()
            .0;
        let diagnostic: serde_json::Value = serde_json::from_str(diagnostic).unwrap();
        let (shape, origin) = if index == MALFORMED_SENDS - 1 {
            ("wrong_kind", "unknown")
        } else {
            ("absent", "absent_in_selected_candidate")
        };
        assert_eq!(
            diagnostic,
            serde_json::json!({"source":"content_json", "action_index":index % 2,
            "selected_type":shape, "validation_type":shape, "shared_value":true,
            "origin":origin})
        );
        if index != 0 {
            assert!(
                request
                    .to_string()
                    .contains(&format!("actions[{}].type is required", (index - 1) % 2))
            );
        }
    }
    assert!(pending.is_empty());
    assert!(!root.exists());
}

/// A streaming request may return a non-SSE JSON error response. No decoder
/// callback is made, but that body's incurred expense must still be retained.
#[tokio::test]
async fn shared_chat_stream_request_json_error_preserves_response_expense() {
    for family in ["deepseek", "anthropic"] {
        let sends = Arc::new(AtomicUsize::new(0));
        let transport = UnaryUsageTransport {
            anthropic: family == "anthropic",
            outcome: Outcome::HttpStatus,
            sends: sends.clone(),
        };
        let request = unary_retry_request(family);
        if family == "deepseek" {
            assert_unary_expense(
                DeepSeekChatCompletionsProvider::without_auth(transport)
                    .unwrap()
                    .with_stream(true),
                &request,
                family,
                Outcome::HttpStatus,
                sends,
            )
            .await;
        } else {
            assert_unary_expense(
                AnthropicMessagesProvider::new("fixture-key", transport)
                    .unwrap()
                    .with_stream(true),
                &request,
                family,
                Outcome::HttpStatus,
                sends,
            )
            .await;
        }
    }
}

fn unary_retry_request(family: &str) -> ModelRequest {
    assemble_model_request(
        &ModelProfile {
            provider: family.into(),
            model: if family == "deepseek" {
                "deepseek-v4-pro".into()
            } else {
                "fixture".into()
            },
            model_capabilities: Default::default(),
            reasoning_profile: Some("high".into()),
            latency_preference: None,
            multimodal_required: false,
            provider_options: Default::default(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "fixture".into(),
            content: "inspect retry".into(),
        }])
        .unwrap(),
    )
    .unwrap()
}

/// The actual DeepSeek forced-MAAP exchange must not overtake the first wire
/// observation's ACK, and neither dropped consumers nor cancellation may send
/// attempt two. No provider, filesystem or subprocess participates.
#[tokio::test]
async fn deepseek_second_physical_send_waits_for_ack_and_refuses_delivery_loss() {
    for ending in 0..5 {
        let sends = Arc::new(AtomicUsize::new(0));
        let transport = ForcedRetryTransport {
            first: true.into(),
            second: UnaryUsageTransport {
                anthropic: false,
                outcome: Outcome::Valid,
                sends: sends.clone(),
            },
        };
        let provider = DeepSeekChatCompletionsProvider::without_auth(transport).unwrap();
        let request = unary_retry_request("deepseek");
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let pending = PendingProviderWireObservations::default();
        let reported = Arc::new(Mutex::new(ProviderReportedUsage::default()));
        let observer = ProviderWireRequestObserver::new("retry-ack-original", "%1", sender)
            .with_pending_observations(pending.clone())
            .with_reported_usage(reported.clone());
        let observed = ObservedAsyncModelProvider::new(
            &provider,
            &observer,
            ProviderRequestPurpose::Execution,
        );
        let mut call = Box::pin(tokio::task::unconstrained(
            observed.send_request_async(&request),
        ));
        if ending == 0 {
            // An already-closed required sink cannot admit even attempt one.
            drop(receiver);
            let error = call.await.unwrap_err();
            assert_eq!(error.provider_incurred_usage().input_tokens, 0);
            assert_eq!(sends.load(Ordering::SeqCst), 0);
            assert!(pending.is_empty());
            assert!(observed.send_request_async(&request).await.is_err());
            assert_eq!(sends.load(Ordering::SeqCst), 0);
            continue;
        }
        let first = tokio::select! {
            biased;
            _ = &mut call => panic!("retry advanced before first observation ACK"),
            observation = receiver.recv() => observation.unwrap(),
        };
        assert_eq!(first.attempt_index, 1);
        assert_eq!(first.conversation_id, "retry-ack-original");
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(reported.lock().unwrap().usage.input_tokens, 10);
        pending.acknowledge("foreign-wire-id");
        std::future::poll_fn(|cx| {
            assert!(call.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        if ending == 1 {
            drop(call);
            assert_eq!(pending.snapshot(), vec![first]);
            assert_eq!(reported.lock().unwrap().known_observations, 1);
            continue;
        }
        if ending == 2 {
            drop(receiver);
            let error = call.await.unwrap_err();
            assert_eq!(error.provider_incurred_usage().input_tokens, 10);
            assert_eq!(pending.snapshot(), vec![first]);
            assert_eq!(sends.load(Ordering::SeqCst), 1);
            continue;
        }
        pending.acknowledge(&first.request_id);
        if ending == 4 {
            // Both exact ACK and closure are ready before the producer resumes.
            drop(receiver);
            assert!(call.await.is_err());
            assert_eq!(
                sends.load(Ordering::SeqCst),
                1,
                "ACK concealed consumer loss"
            );
            assert!(pending.is_empty(), "the original ACK remains valid");
            assert!(observed.send_request_async(&request).await.is_err());
            assert_eq!(sends.load(Ordering::SeqCst), 1);
            continue;
        }
        let second = tokio::select! {
            biased;
            _ = &mut call => panic!("retry advanced before second observation ACK"),
            observation = receiver.recv() => observation.unwrap(),
        };
        assert_eq!(second.attempt_index, 2);
        assert_ne!(second.request_id, first.request_id);
        assert_eq!(second.conversation_id, first.conversation_id);
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        assert_eq!(pending.snapshot(), vec![second.clone()]);
        pending.acknowledge(&second.request_id);
        assert!(call.await.unwrap().action_batch.is_some());
        assert!(pending.is_empty());
        assert_eq!(reported.lock().unwrap().known_observations, 2);
    }
}

struct ForcedRetryTransport {
    first: std::sync::atomic::AtomicBool,
    second: UnaryUsageTransport,
}

impl AsyncProviderHttpTransport for ForcedRetryTransport {
    fn send_async<'a>(
        &'a self,
        request: &'a ProviderHttpRequest,
    ) -> Pin<
        Box<dyn Future<Output = mez_agent::ProviderHttpResult<ProviderHttpResponse>> + Send + 'a>,
    > {
        Box::pin(async move {
            if self.first.swap(false, Ordering::SeqCst) {
                self.second.sends.fetch_add(1, Ordering::SeqCst);
                Ok(ProviderHttpResponse {
                    status_code: 200,
                    headers: Default::default(),
                    body: serde_json::json!({"model":"deepseek-v4-pro", "choices":[{
                        "message":{"role":"assistant","content":"plain first response"}}],
                        "usage":{"prompt_tokens":10,"completion_tokens":4}})
                    .to_string(),
                })
            } else {
                let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
                assert_eq!(body["stream"], false);
                assert_eq!(body["thinking"]["type"], "disabled");
                assert!(body.get("tool_choice").is_some());
                self.second.send_async(request).await
            }
        })
    }
}

/// Genuine auto-thinking -> forced MAAP retry: report each concrete attempt
/// separately, and retain second-send expense even when its output is refused.
#[tokio::test]
async fn deepseek_unary_retry_failures_preserve_distinct_attempt_expense() {
    for outcome in [
        Outcome::Transport,
        Outcome::MissingContent,
        Outcome::MalformedMaap,
        Outcome::OutputLimit,
        Outcome::HttpStatus,
        Outcome::AbsentUsage,
        Outcome::ZeroUsage,
        Outcome::PartialUsage,
        Outcome::InvalidUsage,
        Outcome::InvalidJson,
        Outcome::MissingMaap,
        Outcome::Valid,
        Outcome::ValidAbsentUsage,
        Outcome::ValidZeroUsage,
    ] {
        let sends = Arc::new(AtomicUsize::new(0));
        let transport = ForcedRetryTransport {
            first: true.into(),
            second: UnaryUsageTransport {
                anthropic: false,
                outcome,
                sends: sends.clone(),
            },
        };
        let provider = DeepSeekChatCompletionsProvider::without_auth(transport).unwrap();
        let request = unary_retry_request("deepseek");
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        let pending = PendingProviderWireObservations::default();
        let reported = Arc::new(Mutex::new(ProviderReportedUsage::default()));
        let observer = ProviderWireRequestObserver::new("retry-original", "%1", sender)
            .with_pending_observations(pending.clone())
            .with_reported_usage(reported.clone());
        let observed = ObservedAsyncModelProvider::new(
            &provider,
            &observer,
            ProviderRequestPurpose::Execution,
        );
        let (result, delivered) = observe_and_acknowledge_for_test(
            observed.send_request_async(&request),
            &mut receiver,
            &pending,
        )
        .await;
        assert_eq!(
            result.is_ok(),
            matches!(
                outcome,
                Outcome::Valid | Outcome::ValidAbsentUsage | Outcome::ValidZeroUsage
            ),
            "{outcome:?}: {result:?}"
        );
        let [first, second]: [_; 2] = delivered.try_into().unwrap();
        assert_eq!((first.attempt_index, second.attempt_index), (1, 2));
        assert_ne!(first.request_id, second.request_id);
        assert_eq!(second.retry_reason.as_deref(), Some("provider_forced_maap"));
        assert_eq!(first.conversation_id, "retry-original");
        assert_eq!(second.conversation_id, "retry-original");
        assert_eq!(
            first.usage_presence,
            Some(mez_agent::ModelTokenUsagePresence {
                input: true,
                output: true
            })
        );
        assert_eq!(
            first.usage.map(|u| (u.input_tokens, u.output_tokens)),
            Some((10, 4))
        );
        let present = !matches!(
            outcome,
            Outcome::Transport
                | Outcome::AbsentUsage
                | Outcome::ValidAbsentUsage
                | Outcome::InvalidUsage
                | Outcome::InvalidJson
        );
        let expected =
            if !present || matches!(outcome, Outcome::ZeroUsage | Outcome::ValidZeroUsage) {
                (0, 0)
            } else if matches!(outcome, Outcome::PartialUsage) {
                (0, 7)
            } else {
                (11, 7)
            };
        assert_eq!(
            second.usage.map(|u| (u.input_tokens, u.output_tokens)),
            present.then_some(expected),
            "{outcome:?}: {result:?}"
        );
        assert_eq!(
            second.usage_presence,
            Some(mez_agent::ModelTokenUsagePresence {
                input: present && !matches!(outcome, Outcome::PartialUsage),
                output: present,
            }),
            "{outcome:?}"
        );
        assert_eq!(second.succeeded, result.is_ok());
        assert!(pending.is_empty());
        assert!(receiver.try_recv().is_err());
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        let reported = *reported.lock().unwrap();
        assert_eq!(reported.known_observations, 1 + u64::from(present));
        assert_eq!(
            (reported.usage.input_tokens, reported.usage.output_tokens),
            (10 + expected.0, 4 + expected.1)
        );
    }
}
