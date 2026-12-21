//! Native server-scoped Cursor persistent pairing through real daemon ancestry
//! and Unix writer credentials. No helper-supplied PID/token replaces writer or
//! topology proof, and no live successor pane is required.

use super::*;
use crate::integrations::harness_pairing;
use crate::runtime::UnixOriginStream;
use crate::storage::token_usage::TokenUsageStore;
use std::os::fd::AsRawFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) async fn paired_dispatch(
    service: &mut RuntimeSessionService,
    connection: &mut ControlConnectionState,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc":"2.0",
        "id":"cursor-paired-test",
        "method":method,
        "params":params,
    })
    .to_string();
    let reply = service.dispatch_runtime_control_body_for_connection(&body, connection);
    serde_json::from_str(&reply).unwrap()
}

/// Capacity setup sends many callbacks on one route. Retry only a refusal
/// that proves the transaction did not acquire its lock or change state.
pub(super) async fn paired_dispatch_after_lock_contention(
    service: &mut RuntimeSessionService,
    connection: &mut ControlConnectionState,
    params: serde_json::Value,
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let reply = paired_dispatch(
            service,
            connection,
            "agent/external/cursor-paired",
            params.clone(),
        )
        .await;
        if reply["error"]["data"]["mezzanine_code"] != "rate_limited"
            || reply["error"]["message"] != "Cursor route transaction busy"
            || tokio::time::Instant::now() >= deadline
        {
            return reply;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(super) async fn spawn_origin_helper(
    fixture: &mut Fixture,
) -> Option<(ControlConnectionState, tokio::net::UnixStream)> {
    fixture.socket.write_all(&[4]).await.unwrap();
    let (mut helper_socket, _) =
        tokio::time::timeout(Duration::from_secs(10), fixture.listener.accept())
            .await
            .unwrap()
            .unwrap();
    let uid = crate::runtime::current_effective_uid();
    let origin = match crate::runtime::capture_unix_origin(helper_socket.as_raw_fd(), uid) {
        Ok(origin) => origin,
        Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT) => return None,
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
    Some((connection, helper_socket))
}

fn server_instance(service: &RuntimeSessionService) -> String {
    let pid = std::process::id();
    let start = harness_pairing::current_process_start_token(pid);
    harness_pairing::server_instance_id(
        pid,
        start,
        &service.session.id.to_string(),
        service.session.created_at_unix_seconds(),
    )
}

fn launch_envelope(
    config_root: &std::path::Path,
    runtime_root: &std::path::Path,
    service: &RuntimeSessionService,
) -> (String, String) {
    let session_id = service.session.id.to_string();
    let created_at = service.session.created_at_unix_seconds();
    let pid = std::process::id();
    let start = harness_pairing::current_process_start_token(pid);
    let instance = harness_pairing::server_instance_id(pid, start, &session_id, created_at);
    let envelope = harness_pairing::create_launch_envelope(
        config_root,
        runtime_root,
        &runtime_root.join("control.sock"),
        &session_id,
        "@1",
        "%1",
        &instance,
        pid,
        start,
        created_at,
    )
    .unwrap();
    let token = harness_pairing::parse_envelope(&envelope).unwrap().token;
    (instance, token)
}

/// Publishes the resolver's route for an actual native creator. These admission
/// tests exercise handoff independent of discovery; the installed test drives it.
pub(super) fn publish_route(
    fixture: &Fixture,
    target: &RuntimeSessionService,
    generation: u64,
    token: Option<&str>,
) {
    let root = target.integration.config_root().unwrap();
    let origin = fixture.connection.unix_origin().unwrap();
    let daemon = origin.identity;
    let receipt = token.map(|token| harness_pairing::read_receipt(root, token).unwrap());
    let route = harness_pairing::PairingState {
        protocol: harness_pairing::PROTOCOL.into(),
        original_server: receipt.as_ref().map_or_else(
            || "no-original".into(),
            |value| value.original_server.clone(),
        ),
        original_socket: receipt
            .as_ref()
            .map_or_else(String::new, |value| value.original_socket.clone()),
        current_server: Some(server_instance(target)),
        current_socket: Some(target.session.socket_path().to_str().unwrap().into()),
        generation,
        token: token.map_or_else(
            || {
                harness_pairing::PairingRoute::no_original(
                    root.to_path_buf(),
                    root.to_path_buf(),
                    &daemon,
                )
                .token
            },
            str::to_owned,
        ),
        daemon_pid: daemon.process_id,
        daemon_start_token: daemon.start_token,
        no_original: token.is_none(),
    };
    harness_pairing::write_state(
        &harness_pairing::state_file_path(
            root,
            origin.uid(),
            daemon.process_id,
            daemon.start_token,
        ),
        &route,
    )
    .unwrap();
}

/// Original persistent worker daemon admits detached per-session lifecycle,
/// preserves generation/stop idempotence without pane authority or usage, and a
/// successor server fences stale old-server completions after sticky handoff.
#[tokio::test(flavor = "current_thread")]
async fn cursor_paired_worker_sessions_handoff_and_fence_stale_completions() {
    let Some(mut fixture) =
        fixture_with_launch_association("cursor-worker", None, true, false).await
    else {
        return;
    };
    let shared = fixture.directory.join("config");
    let usage = shared.join("cursor-paired.sqlite");
    let store = TokenUsageStore::new(&usage);
    store.initialize(current_unix_seconds()).unwrap();
    fixture.service.set_token_usage_store(store);
    let daemon_pid = fixture
        .connection
        .unix_origin()
        .unwrap()
        .identity
        .process_id;
    let inherited = harness_pairing::observed_launch_envelope(daemon_pid)
        .unwrap()
        .unwrap();
    let instance = inherited.original_server;
    let token = inherited.token;
    let Some((mut connection, _helper_socket)) = spawn_origin_helper(&mut fixture).await else {
        return;
    };
    let base = serde_json::json!({
        "launch_token":token,
        "pairing_generation":1,
        "server_instance":instance,
        "external_session_id":"session-a",
    });
    let mut start = base.clone();
    start["event"] = "sessionStart".into();
    start["is_background_agent"] = false.into();
    start["composer_mode"] = "agent".into();
    let (_, unrelated_token) = launch_envelope(&shared, &fixture.directory, &fixture.service);
    publish_route(&fixture, &fixture.service, 1, Some(&unrelated_token));
    let mut unrelated = start.clone();
    unrelated["launch_token"] = unrelated_token.into();
    let refused = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        unrelated,
    )
    .await;
    assert_eq!(
        refused["error"]["message"],
        "Cursor daemon launch association changed"
    );
    assert!(fixture.service.external_agent_rows().is_empty());
    publish_route(&fixture, &fixture.service, 1, Some(&token));
    let origin = fixture.connection.unix_origin().unwrap();
    let publication = harness_pairing::try_route_lock(&shared, origin.uid(), &origin.identity)
        .unwrap()
        .unwrap();
    let busy = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        start.clone(),
    )
    .await;
    assert_eq!(
        busy["error"]["data"]["mezzanine_code"], "rate_limited",
        "{busy}"
    );
    assert!(fixture.service.external_agent_rows().is_empty());
    drop(publication);
    let started = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        start.clone(),
    )
    .await;
    assert_eq!(started["result"]["registered"], true, "{started}");
    assert_eq!(started["result"]["paired"], true, "{started}");
    assert_eq!(started["result"]["usage"], "unavailable-counter-schema");
    assert_eq!(started["result"]["topology"], "worker");
    assert_eq!(started["result"]["no_original"], false);
    assert_eq!(started["result"]["original_server"], instance);
    assert_eq!(started["result"]["rehomed"], false);
    let rows = fixture.service.external_agent_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["harness"], "cursor");
    assert_eq!(rows[0]["pairing_state"], "paired-original");
    assert_eq!(rows[0]["usage_coverage"], "unavailable-counter-schema");
    assert_eq!(rows[0]["topology"], "worker");
    assert_eq!(rows[0]["controls"], serde_json::json!([]));
    assert_eq!(rows[0]["native"], false);
    assert!(fixture.service.live_pane_harness_status("%1").is_none());
    let duplicate_start = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        start.clone(),
    )
    .await;
    assert_eq!(duplicate_start["result"]["registered"], true);
    assert_eq!(
        duplicate_start["result"]["generation"],
        started["result"]["generation"]
    );
    assert_eq!(
        duplicate_start["result"]["expires_at_unix_seconds"],
        started["result"]["expires_at_unix_seconds"]
    );
    let mut prompt = base.clone();
    prompt["event"] = "beforeSubmitPrompt".into();
    prompt["generation_id"] = "turn-a".into();
    let prompt_reply = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        prompt.clone(),
    )
    .await;
    assert_eq!(prompt_reply["result"]["changed"], true, "{prompt_reply}");
    assert_eq!(prompt_reply["result"]["sequence"], 1);
    let duplicate_prompt = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        prompt,
    )
    .await;
    assert_eq!(duplicate_prompt["result"]["changed"], false);
    let mut stop = base.clone();
    stop["event"] = "stop".into();
    stop["generation_id"] = "turn-a".into();
    stop["status"] = "completed".into();
    stop["loop_count"] = 0.into();
    let stopped = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        stop.clone(),
    )
    .await;
    assert_eq!(stopped["result"]["changed"], true, "{stopped}");
    assert_eq!(stopped["result"]["sequence"], 2);
    let duplicate_stop = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        stop.clone(),
    )
    .await;
    assert_eq!(duplicate_stop["result"]["changed"], false);
    assert_eq!(fixture.service.cleanup_cursor_paired_at(u64::MAX), 1);
    assert!(fixture.service.external_agent_rows().is_empty());
    let replay = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        stop,
    )
    .await;
    assert_eq!(replay["result"]["changed"], false, "{replay}");
    assert_eq!(replay["result"]["sequence"], 2);
    let replay = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        start,
    )
    .await;
    assert_eq!(replay["result"]["expires_at_unix_seconds"], 0, "{replay}");
    assert!(fixture.service.external_agent_rows().is_empty());
    assert_eq!(fixture.service.cleanup_cursor_paired_at(u64::MAX), 0);
    let mut session_b = base.clone();
    session_b["external_session_id"] = "session-b".into();
    let mut start_b = session_b.clone();
    start_b["event"] = "sessionStart".into();
    assert_eq!(
        paired_dispatch(
            &mut fixture.service,
            &mut connection,
            "agent/external/cursor-paired",
            start_b,
        )
        .await["result"]["registered"],
        true
    );
    let mut prompt_b = session_b.clone();
    prompt_b["event"] = "beforeSubmitPrompt".into();
    prompt_b["generation_id"] = "turn-b-1".into();
    assert_eq!(
        paired_dispatch(
            &mut fixture.service,
            &mut connection,
            "agent/external/cursor-paired",
            prompt_b,
        )
        .await["result"]["changed"],
        true
    );
    assert_eq!(fixture.service.external_agent_rows().len(), 1);
    let mut end_a = base.clone();
    end_a["event"] = "sessionEnd".into();
    let ended = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        end_a.clone(),
    )
    .await;
    assert_eq!(ended["result"]["retired"], true, "{ended}");
    assert_eq!(ended["result"]["changed"], true, "{ended}");
    let repeated_end = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        end_a,
    )
    .await;
    assert_eq!(repeated_end["result"]["retired"], true, "{repeated_end}");
    assert_eq!(repeated_end["result"]["changed"], false, "{repeated_end}");
    assert_eq!(
        repeated_end["result"]["sequence"],
        ended["result"]["sequence"]
    );
    let mut reused = base.clone();
    reused["event"] = "sessionStart".into();
    let refused = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        reused,
    )
    .await;
    assert_eq!(
        refused["error"]["message"],
        "Cursor paired session unavailable"
    );
    let rows = fixture.service.external_agent_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["external_session_id"], "session-b");

    // An end observed before its start seals that label for this daemon too.
    let mut early_end = base.clone();
    early_end["external_session_id"] = "late-start".into();
    early_end["event"] = "sessionEnd".into();
    let settled = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        early_end.clone(),
    )
    .await;
    assert_eq!(settled["result"]["retired"], true, "{settled}");
    early_end["event"] = "sessionStart".into();
    let late = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        early_end,
    )
    .await;
    assert_eq!(
        late["error"]["message"],
        "Cursor paired session unavailable"
    );
    assert_eq!(fixture.service.external_agent_rows().len(), 1);

    // Successor server shares the config root, receipt and daemon identity.
    let mut second = RuntimeServiceFixture::new()
        .control_socket(shared.join("successor.sock"))
        .created_at_unix_seconds(200)
        .build();
    second.set_config_root(shared.clone());
    let successor = server_instance(&second);
    assert_ne!(successor, instance);
    // Fill the successor with an unrelated daemon's sessions. Their idle
    // leases hide the rows but do not release the local admission slots.
    let Some(mut occupier) = super::fixture("cursor-worker").await else {
        return;
    };
    publish_route(&occupier, &second, 1, None);
    let Some((mut occupier_writer, _occupier_socket)) = spawn_origin_helper(&mut occupier).await
    else {
        return;
    };
    let mut occupied = serde_json::json!({
        "no_original": true,
        "pairing_generation": 1,
        "server_instance": successor,
        "event": "sessionStart",
    });
    let method = "agent/external/cursor-paired";
    for index in 0..128 {
        occupied["external_session_id"] = format!("occupied-{index}").into();
        let reply = paired_dispatch_after_lock_contention(
            &mut second,
            &mut occupier_writer,
            occupied.clone(),
        )
        .await;
        assert_eq!(reply["result"]["registered"], true, "{reply}");
    }
    assert_eq!(second.cleanup_cursor_paired_at(u64::MAX), 128);
    assert!(second.external_agent_rows().is_empty());
    publish_route(&fixture, &second, 2, Some(&token));
    assert!(fixture.service.external_agent_rows().is_empty());
    let mut stale_end = session_b.clone();
    stale_end["event"] = "sessionEnd".into();
    let refused = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        stale_end.clone(),
    )
    .await;
    assert_eq!(refused["error"]["message"], "Cursor daemon route changed");
    let mut moved = session_b.clone();
    moved["pairing_generation"] = 2.into();
    moved["server_instance"] = successor.clone().into();
    moved["event"] = "postToolUse".into();
    moved["generation_id"] = "turn-b-1".into();
    let mut moved_stop = moved.clone();
    moved_stop["event"] = "stop".into();
    moved_stop["status"] = "completed".into();
    moved_stop["loop_count"] = 11.into();
    let settled = paired_dispatch(&mut second, &mut connection, method, moved_stop).await;
    assert_eq!(settled["result"]["observed"], true, "{settled}");
    assert_eq!(settled["result"]["registered"], false);
    assert_eq!(settled["result"]["changed"], true);
    assert_eq!(settled["result"]["sequence"], 2);

    let mut restart = moved.clone();
    restart["event"] = "sessionStart".into();
    restart.as_object_mut().unwrap().remove("generation_id");
    let settled = paired_dispatch(&mut second, &mut connection, method, restart).await;
    assert_eq!(settled["result"]["observed"], true, "{settled}");
    assert_eq!(settled["result"]["registered"], false);
    assert_eq!(settled["result"]["changed"], false);
    assert!(second.external_agent_rows().is_empty());

    occupied["event"] = "sessionEnd".into();
    let ended = paired_dispatch(&mut second, &mut occupier_writer, method, occupied).await;
    assert_eq!(ended["result"]["retired"], true, "{ended}");
    assert_eq!(second.cleanup_cursor_paired_at(u64::MAX), 1);
    let rehomed = paired_dispatch(
        &mut second,
        &mut connection,
        "agent/external/cursor-paired",
        moved,
    )
    .await;
    assert_eq!(rehomed["result"]["observed"], true, "{rehomed}");
    assert_eq!(rehomed["result"]["changed"], false, "{rehomed}");
    assert_eq!(rehomed["result"]["sequence"], 2, "{rehomed}");
    let rows = second.external_agent_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["pairing_state"], "rehomed");
    assert_eq!(rows[0]["rehomed"], true);
    assert_eq!(rows[0]["paired_original_server"], instance.as_str());
    assert_eq!(rows[0]["paired_current_server"], successor.as_str());
    assert_eq!(rows[0]["usage_coverage"], "unavailable-counter-schema");

    // Delayed stop and release for the moved source must not change it.
    let mut stale_stop = session_b.clone();
    stale_stop["event"] = "stop".into();
    stale_stop["generation_id"] = "turn-b-1".into();
    stale_stop["status"] = "completed".into();
    stale_stop["loop_count"] = 0.into();
    for stale in [stale_stop, stale_end] {
        for (service, server) in [
            (&mut second, successor.as_str()),
            (&mut fixture.service, instance.as_str()),
        ] {
            let mut stale = stale.clone();
            stale["server_instance"] = server.into();
            let refused = paired_dispatch(
                service,
                &mut connection,
                "agent/external/cursor-paired",
                stale,
            )
            .await;
            assert_eq!(
                refused["error"]["message"], "Cursor daemon route changed",
                "{refused}"
            );
        }
    }
    let rows = second.external_agent_rows();
    assert_eq!(rows[0]["status"], "ready");
    assert_eq!(rows[0]["stop_loop_count"], 11);
    let mut end_b = session_b;
    end_b["pairing_generation"] = 2.into();
    end_b["server_instance"] = successor.into();
    end_b["event"] = "sessionEnd".into();
    let ended_b = paired_dispatch(
        &mut second,
        &mut connection,
        "agent/external/cursor-paired",
        end_b,
    )
    .await;
    assert_eq!(ended_b["result"]["retired"], true, "{ended_b}");
    assert!(second.external_agent_rows().is_empty());
    let database = rusqlite::Connection::open(&usage).unwrap();
    assert_eq!(
        database
            .query_row("SELECT count(*) FROM token_usage_events", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

/// Two live workers using the same session label must have independent sources
/// and retirement fences even when they share a receiving server.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn cursor_paired_workers_isolate_identical_session_labels() {
    let Some(mut first) = fixture("cursor-worker").await else {
        return;
    };
    let Some(mut second) = fixture("cursor-worker").await else {
        return;
    };
    first.service.set_config_root(first.directory.clone());
    let instance = server_instance(&first.service);
    // Both workers select the same receiver; their real socket writers still
    // supply distinct daemon ancestry. Discovery itself is tested separately.
    publish_route(&first, &first.service, 1, None);
    publish_route(&second, &first.service, 1, None);
    let Some((mut first_writer, _first_socket)) = spawn_origin_helper(&mut first).await else {
        return;
    };
    let Some((mut second_writer, _second_socket)) = spawn_origin_helper(&mut second).await else {
        return;
    };
    let method = "agent/external/cursor-paired";
    let start = serde_json::json!({
        "no_original": true,
        "pairing_generation": 1,
        "server_instance": instance,
        "external_session_id": "shared-claim",
        "event": "sessionStart",
    });
    let a = paired_dispatch(&mut first.service, &mut first_writer, method, start.clone()).await;
    let b = paired_dispatch(
        &mut first.service,
        &mut second_writer,
        method,
        start.clone(),
    )
    .await;
    assert_eq!(a["result"]["registered"], true, "{a}");
    assert_eq!(b["result"]["registered"], true, "{b}");
    assert_ne!(a["result"]["agent_id"], b["result"]["agent_id"]);
    let rows = first.service.external_agent_rows();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|row| row["paired_source_id"].is_string()));
    assert_ne!(rows[0]["paired_source_id"], rows[1]["paired_source_id"]);

    let mut prompt = start.clone();
    prompt["event"] = "beforeSubmitPrompt".into();
    prompt["generation_id"] = "shared-turn".into();
    let running = paired_dispatch(&mut first.service, &mut second_writer, method, prompt).await;
    assert_eq!(running["result"]["changed"], true, "{running}");
    let mut end = start.clone();
    end["event"] = "sessionEnd".into();
    let retired = paired_dispatch(&mut first.service, &mut first_writer, method, end.clone()).await;
    assert_eq!(retired["result"]["retired"], true, "{retired}");
    let late = paired_dispatch(&mut first.service, &mut first_writer, method, start).await;
    assert_eq!(
        late["error"]["message"],
        "Cursor paired session unavailable"
    );
    let rows = first.service.external_agent_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["agent_id"], b["result"]["agent_id"]);
    assert_eq!(rows[0]["status"], "running");
    assert_eq!(rows[0]["usage_coverage"], "unavailable-counter-schema");
    let retired = paired_dispatch(&mut first.service, &mut second_writer, method, end).await;
    assert_eq!(retired["result"]["retired"], true, "{retired}");
    assert!(first.service.external_agent_rows().is_empty());
}

/// Preexisting persistent daemons without a launch receipt use the explicit
/// no-original fallback, verify the shared root digest, and reject forged or
/// direct-CLI topologies and lower stale generations.
#[tokio::test(flavor = "current_thread")]
async fn cursor_paired_no_original_fallback_and_rejection_controls() {
    let Some(mut fixture) = fixture("cursor-persist").await else {
        return;
    };
    let shared = fixture.directory.clone();
    fixture.service.set_config_root(shared.clone());
    let instance = server_instance(&fixture.service);
    publish_route(&fixture, &fixture.service, 1, None);
    let Some((mut connection, _helper_socket)) = spawn_origin_helper(&mut fixture).await else {
        return;
    };
    let probe = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/pairing-probe",
        serde_json::json!({"no_original": true}),
    )
    .await;
    assert_eq!(
        probe["result"]["server_instance"],
        instance.as_str(),
        "{probe}"
    );
    assert_eq!(
        probe["result"]["config_root_digest"],
        harness_pairing::root_digest(&shared)
    );
    let base = serde_json::json!({
        "no_original":true,
        "pairing_generation":1,
        "server_instance":instance,
        "external_session_id":"session-n",
    });
    let mut start = base.clone();
    start["event"] = "sessionStart".into();
    let started = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        start,
    )
    .await;
    assert_eq!(started["result"]["registered"], true, "{started}");
    assert_eq!(started["result"]["topology"], "persist");
    assert_eq!(started["result"]["no_original"], true);
    assert_eq!(started["result"]["original_server"], "no-original");
    // A long detach expires visibility, not the daemon-owned session. The
    // first valid activity after reconnect should revive that same identity.
    let expiry = started["result"]["expires_at_unix_seconds"]
        .as_u64()
        .unwrap();
    assert_eq!(fixture.service.cleanup_cursor_paired_at(expiry), 1);
    assert_eq!(fixture.service.cleanup_cursor_paired_at(expiry), 0);
    assert!(fixture.service.external_agent_rows().is_empty());
    let mut resumed = base.clone();
    resumed["event"] = "beforeSubmitPrompt".into();
    resumed["generation_id"] = "turn-n".into();
    let resumed = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        resumed,
    )
    .await;
    assert_eq!(resumed["result"]["changed"], true, "{resumed}");
    let rows = fixture.service.external_agent_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["agent_id"], started["result"]["agent_id"]);
    assert_eq!(
        rows[0]["observer_epoch"],
        started["result"]["observer_epoch"]
    );
    assert_eq!(rows[0]["pairing_state"], "no-original");
    assert_eq!(rows[0]["no_original"], true);
    assert_eq!(rows[0]["paired_original_server"], "no-original");
    assert_eq!(rows[0]["usage_coverage"], "unavailable-counter-schema");
    let mut unpublished = base.clone();
    unpublished["pairing_generation"] = 2.into();
    unpublished["event"] = "beforeSubmitPrompt".into();
    unpublished["generation_id"] = "turn-n".into();
    let refused = paired_dispatch(
        &mut fixture.service,
        &mut connection,
        "agent/external/cursor-paired",
        unpublished,
    )
    .await;
    assert_eq!(refused["error"]["message"], "Cursor daemon route changed");
    let mut wrong_server = base.clone();
    wrong_server["server_instance"] = "other-server".into();
    wrong_server["event"] = "beforeSubmitPrompt".into();
    wrong_server["generation_id"] = "turn-n".into();
    assert!(
        paired_dispatch(
            &mut fixture.service,
            &mut connection,
            "agent/external/cursor-paired",
            wrong_server,
        )
        .await
        .get("error")
        .is_some()
    );
    let mut forged = base;
    forged["no_original"] = serde_json::Value::Null;
    forged["launch_token"] = "A".repeat(43).into();
    forged["event"] = "sessionStart".into();
    assert!(
        paired_dispatch(
            &mut fixture.service,
            &mut connection,
            "agent/external/cursor-paired",
            forged,
        )
        .await
        .get("error")
        .is_some()
    );

    let Some(mut direct) = super::fixture("hold").await else {
        return;
    };
    let direct_root = direct.directory.clone();
    direct.service.set_config_root(direct_root.clone());
    let (direct_instance, direct_token) =
        launch_envelope(&direct_root, &direct_root, &direct.service);
    let Some((mut direct_connection, _direct_helper)) = spawn_origin_helper(&mut direct).await
    else {
        return;
    };
    let refused_direct = paired_dispatch(
        &mut direct.service,
        &mut direct_connection,
        "agent/external/cursor-paired",
        serde_json::json!({
            "launch_token":direct_token,
            "pairing_generation":1,
            "server_instance":direct_instance,
            "external_session_id":"session-direct",
            "event":"sessionStart",
        }),
    )
    .await;
    assert_eq!(
        refused_direct["error"]["message"],
        "Cursor persistent daemon topology unavailable"
    );
    assert!(direct.service.external_agent_rows().is_empty());
}
