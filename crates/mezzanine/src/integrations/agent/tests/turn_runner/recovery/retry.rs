//! Turn runner retry tests.

use super::*;

#[test]
/// Verifies that malformed provider-native MAAP output can also be repaired
/// without surfacing the malformed output as a durable turn when the retry
/// returns a valid action batch.
fn turn_runner_retries_malformed_provider_maap_output() {
    let turn = turn();
    let malformed =
        crate::MezError::invalid_args("provider MAAP output is malformed: missing required field")
            .with_provider_raw_text(
                r#"{"rationale":"test action batch rationale","actions":[{"type":"say"}]}"#,
            );
    let corrected = ModelResponse {
        provider: "batch".to_string(),
        model: "test".to_string(),
        raw_text: "corrected malformed response".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(MaapBatch {
            rationale: "test action batch rationale".to_string(),

            actions: vec![say_action("say-1", "Corrected.")],
        }),
        provider_transcript_events: Vec::new(),
    };
    let provider = SequencedProvider::new(vec![Err(malformed), Ok(corrected)]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "reply".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .find(|message| {
                message.content.contains(
                    r#"{"rationale":"test action batch rationale","actions":[{"type":"say"}]}"#,
                )
            })
            .unwrap()
            .content
            .contains(r#"{"rationale":"test action batch rationale","actions":[{"type":"say"}]}"#),
        "{:?}",
        requests[1].messages
    );
    assert!(
        execution
            .request
            .messages
            .iter()
            .all(|message| !message.content.contains("[MAAP repair state]")),
        "{:?}",
        execution.request.messages
    );
}

#[test]
/// Verifies malformed provider MAAP output is repairable without an excerpt.
///
/// The malformed-output diagnostic is crate-owned text the provider boundary
/// writes when the model's output could not be parsed, and the repair request's
/// excerpt only enriches the evidence. Coupling repairability to an attached
/// excerpt classified the same malformed output as terminal whenever the boundary
/// withheld the text, so this turn shape must still reach the repair request.
fn turn_runner_repairs_malformed_provider_maap_output_without_raw_excerpt() {
    let turn = turn();
    let malformed =
        crate::MezError::invalid_args("provider MAAP output is malformed: missing required field");
    let corrected = ModelResponse {
        provider: "batch".to_string(),
        model: "test".to_string(),
        raw_text: "corrected malformed response".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(MaapBatch {
            rationale: "test action batch rationale".to_string(),
            actions: vec![say_action("say-1", "Corrected.")],
        }),
        provider_transcript_events: Vec::new(),
    };
    let provider = SequencedProvider::new(vec![Err(malformed), Ok(corrected)]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "reply".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "a malformed output without an excerpt must still reach a repair request"
    );
    let repair_text = requests[1]
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        repair_text.contains(mez_agent::MAAP_REPAIR_EVIDENCE_PREFIX),
        "the repair request must carry the evidence block: {repair_text}"
    );
    assert!(
        repair_text
            .contains("validation_error=provider MAAP output is malformed: missing required field"),
        "the evidence block must name the malformed output: {repair_text}"
    );
    assert!(
        repair_text.contains("previous_response_excerpt:\n"),
        "a withheld excerpt must render as an empty state field instead of dropping the block: {repair_text}"
    );
}
#[test]
/// Verifies exhausted malformed-output repairs still report the provider cause.
///
/// The default MAAP repair budget accepts five corrective requests. When the
/// model repeats the same malformed action batch, the terminal failure summary
/// must still surface the recorded provider diagnostic, including the location
/// of the malformed action, instead of collapsing to the generic missing-cause
/// message that hides what the model had to correct.
fn turn_runner_reports_provider_cause_after_exhausted_maap_repairs() {
    let turn = turn();
    let malformed = || {
        crate::MezError::invalid_args(
            "provider MAAP output is malformed: actions[0].type is required",
        )
        .with_provider_raw_text(
            r#"{"rationale":"test action batch rationale","actions":[{"status":"final","text":"done"}]}"#,
        )
    };
    let provider = SequencedProvider::new(vec![
        Err(malformed()),
        Err(malformed()),
        Err(malformed()),
        Err(malformed()),
        Err(malformed()),
        Err(malformed()),
        Ok(ModelResponse {
            provider: "batch".to_string(),
            model: "test".to_string(),
            raw_text: "summary after exhausted repairs".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![say_action("say-1", "The provider output was malformed.")],
            }),
            provider_transcript_events: Vec::new(),
        }),
    ]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "reply".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert_eq!(provider.requests().len(), 7);
    let facts = execution.recovery_facts().unwrap();
    assert_eq!(facts.attempt_limit, 5);
    assert_eq!(facts.repair_calls_started, 5);
    assert_eq!(facts.provider_calls_started, 6);
    assert!(!facts.batch_planned);
    assert!(
        provider.requests()[1]
            .messages
            .iter()
            .any(|message| message.content.contains("actions[0].type is required")),
        "repair request must carry the located corrective diagnostic: {:?}",
        provider.requests()[1].messages
    );
    let failure = mez_agent::outcome::classify_agent_execution_failure(&execution);
    assert_eq!(failure.stage(), "provider_error");
    assert!(
        failure.message().contains("actions[0].type is required"),
        "{}",
        failure.message()
    );
}

#[test]
/// Verifies a provider rejection caused by incomplete native tool-call
/// continuity enters the bounded MAAP repair flow rather than becoming a
/// terminal provider failure.
///
/// DeepSeek reports this condition as an HTTP 400 invalid-state response, but
/// the model can recover by emitting a corrected action batch after receiving
/// the controller diagnostic. The repair request must retain that diagnostic
/// ephemerally and the corrected execution must not persist it.
fn turn_runner_retries_deepseek_missing_tool_result_continuity_error() {
    let turn = turn();
    let continuity_error = crate::MezError::invalid_state(
        "DeepSeek Chat Completions API returned status 400: An assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'. (insufficient tool messages following tool_calls message)",
    );
    let corrected = ModelResponse {
        provider: "batch".to_string(),
        model: "test".to_string(),
        raw_text: "corrected DeepSeek continuity response".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(MaapBatch {
            rationale: "test action batch rationale".to_string(),

            actions: vec![say_action("say-1", "Corrected DeepSeek continuity.")],
        }),
        provider_transcript_events: Vec::new(),
    };
    let provider = SequencedProvider::new(vec![Err(continuity_error), Ok(corrected)]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "reply".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].interaction_kind,
        mez_agent::ModelInteractionKind::MaapRepair
    );
    assert!(requests[1].messages.iter().any(|message| {
        message
            .content
            .contains("insufficient tool messages following tool_calls message")
    }));
    assert!(
        execution
            .request
            .messages
            .iter()
            .all(|message| !message.content.contains("[MAAP repair state]")),
        "{:?}",
        execution.request.messages
    );
}

#[test]
/// Verifies a provider response with no parsed MAAP batch enters the same
/// ephemeral repair flow as malformed provider-native MAAP output instead of
/// becoming an immediate failed turn.
fn turn_runner_retries_missing_provider_action_batch() {
    let turn = turn();
    let missing_batch = ModelResponse {
        provider: "batch".to_string(),
        model: "test".to_string(),
        raw_text: "plain text without maap".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    };
    let corrected = ModelResponse {
        provider: "batch".to_string(),
        model: "test".to_string(),
        raw_text: "corrected missing batch response".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(MaapBatch {
            rationale: "test action batch rationale".to_string(),

            actions: vec![say_action("say-1", "Corrected missing batch.")],
        }),
        provider_transcript_events: Vec::new(),
    };
    let provider = SequencedProvider::new(vec![Ok(missing_batch), Ok(corrected)]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "reply".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.iter().any(|message| {
        message
            .content
            .contains("provider response did not include a parsed MAAP action_batch")
            && message.content.contains("plain text without maap")
    }));
    assert!(
        execution
            .request
            .messages
            .iter()
            .all(|message| !message.content.contains("[MAAP repair state]")),
        "{:?}",
        execution.request.messages
    );
}

#[test]
/// Verifies failure-summary provider calls retry transient transport failures.
///
/// The final failure summary is best-effort, but the summary request is still a
/// provider interaction. A transient transport failure while asking for the
/// summary should use the same retry classification instead of immediately
/// collapsing to the unsummarized terminal provider error.
fn turn_runner_retries_retryable_failure_summary_provider_call() {
    let turn = turn();
    let provider = SequencedProvider::new(vec![
        Err(crate::MezError::invalid_state(
            "provider schema rejected request",
        )),
        Err(crate::MezError::invalid_state(
            "provider HTTP response read failed: error decoding response body",
        )),
        Ok(ModelResponse {
            provider: "batch".to_string(),
            model: "test".to_string(),
            raw_text: "summary after retry".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![say_action(
                    "say-1",
                    "The provider failed before any action ran.",
                )],
            }),
            provider_transcript_events: Vec::new(),
        }),
    ]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "hello".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert!(
        execution
            .response
            .raw_text
            .contains("controller_failure_summary")
    );
    assert_eq!(provider.requests().len(), 3);
}

#[test]
/// Verifies repair responses can recover by routing disallowed actions through capability negotiation.
///
/// A repair interaction may expose only `say` and `request_capability` while
/// the model still emits a valid concrete action such as `shell_command`. The
/// runner should convert that disallowed concrete action into a capability
/// continuation, avoid the terminal failure-summary path, and keep ephemeral
/// repair instructions out of the durable request.
fn turn_runner_routes_repair_disallowed_shell_action_through_capability_recovery() {
    let turn = turn();
    let provider = SequencedProvider::new(vec![
        Ok(ModelResponse {
            provider: "batch".to_string(),
            model: "test".to_string(),
            raw_text: "malformed response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        }),
        Ok(ModelResponse {
            provider: "batch".to_string(),
            model: "test".to_string(),
            raw_text: "repair emitted shell command".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![shell_action("shell-repair")],
            }),
            provider_transcript_events: Vec::new(),
        }),
        Ok(ModelResponse {
            provider: "batch".to_string(),
            model: "test".to_string(),
            raw_text: "ready".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![say_action("say-1", "Ready.")],
            }),
            provider_transcript_events: Vec::new(),
        }),
    ]);
    let policy =
        PermissionPolicy::default().with_approval_policy(mez_agent::ApprovalPolicy::FullAccess);
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn.clone(),
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "inspect the workspace".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    assert_eq!(execution.response.raw_text, "repair emitted shell command");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].interaction_kind,
        mez_agent::ModelInteractionKind::MaapRepair
    );
    let recovery_request = &requests[1];
    let action_types = recovery_request.allowed_actions.action_type_names();
    assert!(action_types.contains(&"shell_command"), "{action_types:?}");
    assert!(action_types.contains(&"apply_patch"), "{action_types:?}");
    assert!(
        recovery_request
            .messages
            .iter()
            .any(|message| message.content.contains("[MAAP repair state]")),
        "{:?}",
        recovery_request.messages
    );
}

#[test]
/// Verifies terminal provider/controller failures get one response-only
/// characterization pass. The summary request exposes only `say`, which lets
/// the model explain the failure without recursively requesting tools or
/// capabilities after the controller has already failed the turn.
fn turn_runner_summarizes_terminal_provider_failure_with_say_only_request() {
    let turn = turn();
    let provider = SequencedProvider::new(vec![
        Err(crate::MezError::invalid_state(
            "provider schema rejected request",
        )),
        Ok(ModelResponse {
            provider: "batch".to_string(),
            model: "test".to_string(),
            raw_text: "summary".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![AgentAction {
                    id: "say-1".to_string(),

                    payload: AgentActionPayload::Say {
                        status: mez_agent::SayStatus::Progress,
                        text: "The provider request failed before an action could run.".to_string(),
                        content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        }),
    ]);
    let policy = PermissionPolicy::default();
    let approvals = SessionApprovalStore::default();
    let mut ledger = AgentTurnLedger::new(false);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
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
        issue_actions_enabled: true,
    };

    let execution = runner
        .run_turn(
            &mut ledger,
            turn,
            AgentContext::new(vec![ContextBlock {
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                label: "user".to_string(),
                content: "hello".to_string(),
            }])
            .unwrap(),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert_eq!(execution.action_results.len(), 1);
    assert_eq!(execution.action_results[0].status, ActionStatus::Succeeded);
    let summary_batch = execution.response.action_batch.as_ref().unwrap();
    match &summary_batch.actions[0].payload {
        AgentActionPayload::Say { status, .. } => {
            assert_eq!(*status, mez_agent::SayStatus::Final)
        }
        payload => panic!("unexpected payload: {payload:?}"),
    }
    assert!(execution.response.raw_text.contains("provider_error"));
    assert!(
        execution
            .response
            .raw_text
            .contains("controller_failure_summary")
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].allowed_actions, requests[0].allowed_actions);
    let failure_evidence = requests[1]
        .messages
        .iter()
        .find(|message| message.content.contains("[failure summary evidence]"))
        .expect("bounded failure-summary evidence");
    assert!(failure_evidence.content.contains("stage=provider_error"));
    assert!(failure_evidence.content.contains("error_kind=InvalidState"));
    assert!(
        !failure_evidence
            .content
            .contains("provider schema rejected request"),
        "{failure_evidence:?}"
    );
    assert!(
        requests[1]
            .messages
            .iter()
            .find(|message| message.content.contains("[failure summary state]"))
            .unwrap()
            .content
            .contains("[failure summary state]"),
        "{:?}",
        requests[1].messages
    );
}
