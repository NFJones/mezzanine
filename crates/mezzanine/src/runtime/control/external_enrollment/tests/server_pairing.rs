//! Native server-scoped Codex pairing through real daemon ancestry and Unix writer
//! credentials. No helper-supplied PID/token replaces writer or topology proof.

use super::*;
use crate::integrations::harness_pairing;
use crate::runtime::UnixOriginStream;
use crate::storage::token_usage::TokenUsageStore;
use std::os::fd::AsRawFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn paired_exchange(
    fixture: &mut Fixture,
    connection: &mut ControlConnectionState,
    params: serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc":"2.0",
        "id":"paired-test",
        "method":"agent/external/codex-paired",
        "params":params,
    })
    .to_string();
    let reply = fixture
        .service
        .dispatch_runtime_control_body_for_connection(&body, connection);
    serde_json::from_str(&reply).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn paired_server_admits_detached_source_and_settles_model_request_once() {
    let Some(mut fixture) = fixture("codex-shared").await else {
        return;
    };
    let runtime_root = fixture.directory.clone();
    let store = TokenUsageStore::new(runtime_root.join("paired.sqlite"));
    store.initialize(current_unix_seconds()).unwrap();
    fixture.service.set_token_usage_store(store);
    fixture.service.set_config_root(runtime_root.clone());
    let session_id = fixture.service.session.id.to_string();
    let created_at = fixture.service.session.created_at_unix_seconds();
    let server_pid = std::process::id();
    let server_start = mez_mux::process::process_parent_identity_for_pid(server_pid)
        .unwrap()
        .start_token;
    let server_instance =
        harness_pairing::server_instance_id(server_pid, server_start, &session_id, created_at);
    let socket_path = runtime_root.join("control.sock");
    let envelope = harness_pairing::create_launch_envelope(
        &runtime_root,
        &runtime_root,
        &socket_path,
        &session_id,
        "@1",
        "%1",
        &server_instance,
        server_pid,
        server_start,
        created_at,
    )
    .unwrap();
    let token = harness_pairing::parse_envelope(&envelope).unwrap().token;
    // Hold mode spawns another hold-mode child directly under the
    // app-server-shaped daemon (release byte 4). That real child supplies
    // native writer credentials and app-server parent ancestry without argv.
    fixture.socket.write_all(&[4]).await.unwrap();
    let (mut helper_socket, _) =
        tokio::time::timeout(Duration::from_secs(10), fixture.listener.accept())
            .await
            .unwrap()
            .unwrap();
    let uid = crate::runtime::current_effective_uid();
    let origin = match crate::runtime::capture_unix_origin(helper_socket.as_raw_fd(), uid) {
        Ok(origin) => origin,
        Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT) => return,
        Err(error) => panic!("native origin capture failed: {error}"),
    };
    let mut connection = ControlConnectionState::new(true, false);
    connection
        .bind_authenticated_peer(AuthenticatedPeer::unix_user(uid))
        .unwrap();
    connection
        .bind_unix_origin(std::sync::Arc::new(origin))
        .unwrap();
    {
        let mut qualified =
            UnixOriginStream::new(&mut helper_socket, connection.unix_origin().cloned());
        let mut ready = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(10), qualified.read_exact(&mut ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready, [1]);
    }
    assert!(connection.unix_origin().unwrap().writer_confirmed());
    let base = serde_json::json!({
        "launch_token":token,
        "pairing_generation":1,
        "server_instance":server_instance,
        "external_session_id":"session-a",
    });
    let mut start = base.clone();
    start["event"] = "SessionStart".into();
    start["session_boundary"] = "startup".into();
    let started = paired_exchange(&mut fixture, &mut connection, start).await;
    assert_eq!(started["result"]["registered"], true, "{started}");
    assert_eq!(started["result"]["paired"], true, "{started}");
    assert_eq!(fixture.service.external_agent_rows().len(), 1);
    let mut prompt = base.clone();
    prompt["event"] = "UserPromptSubmit".into();
    prompt["turn_id"] = "turn-a".into();
    let prompt_reply = paired_exchange(&mut fixture, &mut connection, prompt).await;
    assert_eq!(prompt_reply["result"]["observed"], true, "{prompt_reply}");
    let mut pre = base.clone();
    pre["event"] = "PreModelRequest".into();
    pre["turn_id"] = "turn-a".into();
    let pre_reply = paired_exchange(&mut fixture, &mut connection, pre).await;
    assert_eq!(pre_reply["result"]["observed"], true, "{pre_reply}");
    let mut post = base.clone();
    post["event"] = "PostModelRequest".into();
    post["turn_id"] = "turn-a".into();
    post["counters"] = serde_json::json!({
        "input_tokens":10,
        "output_tokens":3,
        "reasoning_tokens":1,
        "cached_input_tokens":2,
        "cache_write_input_tokens":0,
    });
    let post_reply = paired_exchange(&mut fixture, &mut connection, post.clone()).await;
    assert_eq!(post_reply["result"]["accepted"], true, "{post_reply}");
    assert_eq!(post_reply["result"]["durable"], true, "{post_reply}");
    assert_eq!(post_reply["result"]["applied"], true, "{post_reply}");
    let duplicate = paired_exchange(&mut fixture, &mut connection, post).await;
    assert_eq!(duplicate["result"]["accepted"], true, "{duplicate}");
    assert_eq!(duplicate["result"]["durable"], true, "{duplicate}");
    let mut end = base;
    end["event"] = "SessionEnd".into();
    let ended = paired_exchange(&mut fixture, &mut connection, end).await;
    assert_eq!(ended["result"]["retired"], true, "{ended}");
    assert!(fixture.service.external_agent_rows().is_empty());
    helper_socket.write_all(&[2]).await.unwrap();
}
