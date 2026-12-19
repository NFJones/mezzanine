//! Ordinary OpenCode finalized-message accounting over genuine native origins.

use super::*;

fn observation_request(
    enrollment: &serde_json::Value,
    sequence: u64,
    message: serde_json::Value,
) -> JsonRpcRequest {
    crate::control::parse_json_rpc_request(
        &serde_json::json!({"jsonrpc":"2.0","id":format!("opencode-{sequence}"),
        "method":"agent/external/opencode-observation","params":{
            "launch_token":enrollment["result"]["launch_token"],
            "generation":enrollment["result"]["generation"],
            "external_session_id":"session-a","sequence":sequence,"message":message,
        }})
        .to_string(),
    )
    .unwrap()
}

fn completed_message(id: &str, input: u64) -> serde_json::Value {
    serde_json::json!({
        "role":"assistant","sessionID":"session-a","id":id,
        "providerID":"offline-provider","modelID":"offline-model",
        "time":{"completed":current_unix_seconds() * 1000},
        "tokens":{"input":input,"output":7,"reasoning":4,
            "cache":{"read":2,"write":3}},
    })
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_opencode_completed_message_uses_native_source_and_durable_ack() {
    let Some(mut fixture) = fixture("hold").await else {
        return;
    };
    let usage = fixture.directory.join("usage.sqlite");
    fixture
        .service
        .set_token_usage_store(crate::storage::token_usage::TokenUsageStore::new(&usage));
    let mut enroll = request();
    let mut params: serde_json::Value =
        serde_json::from_str(enroll.params.as_deref().unwrap()).unwrap();
    params["harness"] = serde_json::json!("opencode");
    enroll.params = Some(params.to_string());
    let work = fixture
        .service
        .prepare_external_enrollment(&enroll, &fixture.connection)
        .unwrap();
    let native = work.clone();
    let observed = tokio::task::spawn_blocking(move || native.observe())
        .await
        .unwrap();
    let enrollment: serde_json::Value = serde_json::from_str(
        &fixture
            .service
            .complete_external_enrollment(work, observed, &fixture.connection),
    )
    .unwrap();
    assert_eq!(enrollment["result"]["registered"], true);
    assert!(
        fixture
            .service
            .control
            .external_agents()
            .bindings
            .values()
            .all(|binding| {
                binding.enrollment.as_ref().unwrap().usage_owner_is_durable
                    && !binding
                        .enrollment
                        .as_ref()
                        .unwrap()
                        .completed_message_reports_seen
            })
    );

    let first = observation_request(&enrollment, 1, completed_message("message-a", 10));
    let work = fixture
        .service
        .prepare_external_opencode_observation(&first, &fixture.connection)
        .unwrap();
    let commit = work.execute().unwrap();
    assert!(commit.applied);
    let response: serde_json::Value =
        serde_json::from_str(&fixture.service.complete_external_usage(work, Ok(commit))).unwrap();
    assert_eq!(response["result"]["accepted"], true);
    assert_eq!(response["result"]["durable"], true);
    assert_eq!(response["result"]["applied"], true);
    assert_eq!(
        response["result"]["coverage"]["source"],
        "external-reported"
    );
    let rows = fixture.service.external_agent_rows();
    assert!(rows.iter().all(|row| {
        row["harness"] == "opencode"
            && row["usage_coverage"] == "completed-message-external-reported"
    }));

    // Lost durable ACK replay uses the stable message identity without charging twice.
    let work = fixture
        .service
        .prepare_external_opencode_observation(&first, &fixture.connection)
        .unwrap();
    let duplicate = work.execute().unwrap();
    assert!(!duplicate.applied);
    let response: serde_json::Value =
        serde_json::from_str(&fixture.service.complete_external_usage(work, Ok(duplicate)))
            .unwrap();
    assert_eq!(response["result"]["durable"], true);
    assert_eq!(response["result"]["applied"], false);
    let totals: u64 = fixture
        .service
        .external_token_usage(None)
        .values()
        .map(|usage| usage.input_tokens)
        .sum();
    assert_eq!(totals, 15);
    let output: u64 = fixture
        .service
        .external_token_usage(None)
        .values()
        .map(|usage| usage.output_tokens)
        .sum();
    assert_eq!(output, 11);

    // Changed finalized payload for the same message identity conflicts.
    let changed = observation_request(&enrollment, 2, completed_message("message-a", 11));
    let work = fixture
        .service
        .prepare_external_opencode_observation(&changed, &fixture.connection)
        .unwrap();
    let failed = work.execute().unwrap_err();
    assert_eq!(failed.kind(), crate::error::MezErrorKind::Conflict);
    let response: serde_json::Value =
        serde_json::from_str(&fixture.service.complete_external_usage(work, Err(failed))).unwrap();
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("conflicting immutable payload")),
        "{response}"
    );

    // A changed finalized completion millisecond within the same second is
    // still an immutable payload conflict, not a fresh observation.
    let mut same_second = completed_message("message-a", 10);
    same_second["time"]["completed"] =
        serde_json::json!(same_second["time"]["completed"].as_u64().unwrap() + 1);
    let changed_time = observation_request(&enrollment, 2, same_second);
    let work = fixture
        .service
        .prepare_external_opencode_observation(&changed_time, &fixture.connection)
        .unwrap();
    let failed = work.execute().unwrap_err();
    assert_eq!(failed.kind(), crate::error::MezErrorKind::Conflict);
    let response: serde_json::Value =
        serde_json::from_str(&fixture.service.complete_external_usage(work, Err(failed))).unwrap();
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("conflicting immutable payload")),
        "{response}"
    );

    // A distinct finalized message adds one bounded checkpoint in the same group.
    let second = observation_request(&enrollment, 3, completed_message("message-b", 20));
    let work = fixture
        .service
        .prepare_external_opencode_observation(&second, &fixture.connection)
        .unwrap();
    let commit = work.execute().unwrap();
    assert!(commit.applied);
    let response: serde_json::Value =
        serde_json::from_str(&fixture.service.complete_external_usage(work, Ok(commit))).unwrap();
    assert_eq!(response["result"]["durable"], true);
    let totals: u64 = fixture
        .service
        .external_token_usage(None)
        .values()
        .map(|usage| usage.input_tokens)
        .sum();
    assert_eq!(totals, 40);

    // A foreign session or non-assistant snapshot cannot allocate accounting.
    let mut foreign = completed_message("message-c", 1);
    foreign["sessionID"] = serde_json::json!("session-b");
    let foreign = observation_request(&enrollment, 4, foreign);
    assert!(
        fixture
            .service
            .prepare_external_opencode_observation(&foreign, &fixture.connection)
            .is_err()
    );
    let mut user = completed_message("message-d", 1);
    user["role"] = serde_json::json!("user");
    let user = observation_request(&enrollment, 5, user);
    assert!(
        fixture
            .service
            .prepare_external_opencode_observation(&user, &fixture.connection)
            .is_err()
    );
    assert_eq!(
        fixture
            .service
            .external_usage_reservation_counts_for_tests(),
        (0, 0)
    );
    fixture
        .service
        .control
        .external_agents()
        .bindings
        .values()
        .for_each(|binding| {
            assert_eq!(binding.harness, "opencode");
        });
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_opencode_observation_uses_actor_ingress_and_durable_replay() {
    use crate::host::async_runtime::{AsyncRuntimeActorConfig, AsyncRuntimeSessionActor};
    let Some(mut fixture) = fixture("hold").await else {
        return;
    };
    fixture
        .service
        .set_token_usage_store(crate::storage::token_usage::TokenUsageStore::new(
            fixture.directory.join("usage.sqlite"),
        ));
    let mut enroll = request();
    let mut params: serde_json::Value =
        serde_json::from_str(enroll.params.as_deref().unwrap()).unwrap();
    params["harness"] = serde_json::json!("opencode");
    enroll.params = Some(params.to_string());
    let work = fixture
        .service
        .prepare_external_enrollment(&enroll, &fixture.connection)
        .unwrap();
    let native = work.clone();
    let observed = tokio::task::spawn_blocking(move || native.observe())
        .await
        .unwrap();
    let enrollment: serde_json::Value = serde_json::from_str(
        &fixture
            .service
            .complete_external_enrollment(work, observed, &fixture.connection),
    )
    .unwrap();
    let request = observation_request(&enrollment, 1, completed_message("actor-message", 10));
    let frame = crate::control::encode_control_body(
        &serde_json::json!({"jsonrpc":"2.0","id":"opencode-actor",
            "method":request.method,"params":serde_json::from_str::<serde_json::Value>(
                request.params.as_deref().unwrap()).unwrap()})
        .to_string(),
    );
    let service = std::mem::replace(&mut fixture.service, RuntimeServiceFixture::new().build());
    let (handle, actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let actor_task = tokio::spawn(actor.run());
    let first = handle
        .handle_control_input_for_connection(frame.clone(), 8192, fixture.connection.clone())
        .await
        .unwrap();
    let (body, _) = crate::control::decode_control_frame(&first.output, 8192).unwrap();
    let first: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(first["result"]["accepted"], true);
    assert_eq!(first["result"]["durable"], true);
    assert_eq!(first["result"]["applied"], true);
    let second = handle
        .handle_control_input_for_connection(frame, 8192, fixture.connection.clone())
        .await
        .unwrap();
    let (body, _) = crate::control::decode_control_frame(&second.output, 8192).unwrap();
    let second: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(second["result"]["durable"], true);
    assert_eq!(second["result"]["applied"], false);
    handle.shutdown().await.unwrap();
    let exit = actor_task.await.unwrap();
    let totals: u64 = exit
        .service
        .external_token_usage(None)
        .values()
        .map(|usage| usage.input_tokens)
        .sum();
    assert_eq!(totals, 15);
    fixture.service = exit.service;
}
