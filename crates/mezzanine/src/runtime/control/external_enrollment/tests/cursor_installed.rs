//! Installed ordinary Cursor command hooks under genuine pane-native provenance.
//!
//! A test-owned fake vendor executes production-installed helper commands; no
//! real vendor/provider/configuration, fd3 or launcher authority is involved.

use super::*;

/// Starts the installed worker hook before the Unix listener accepts frames.
/// The first callback must survive the probe deadline and arrive via relink.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires freshly built sibling mez binary; installed Cursor relink qualification"]
async fn external_cursor_installed_project_worker_delivers_queued_start() {
    installed_cursor_paired_handoff("cursor-worker", "worker", true, false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires freshly built sibling mez binary; installed Cursor relink qualification"]
async fn external_cursor_installed_persist_delivers_queued_start() {
    installed_cursor_paired_handoff("cursor-persist", "persist", false, false, false).await;
}

/// Models the queue left by an expired relinker without waiting for its timer.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires freshly built sibling mez binary; installed Cursor spool qualification"]
async fn external_cursor_installed_persist_recovers_full_spool() {
    installed_cursor_paired_handoff("cursor-persist", "persist", false, false, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires freshly built sibling mez binary; installed Cursor relink qualification"]
async fn external_cursor_installed_acp_delivers_queued_start() {
    installed_cursor_paired_handoff("cursor-acp", "acp", false, false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires freshly built sibling mez binary; installed Cursor relink qualification"]
async fn external_cursor_installed_no_original_waits_then_rehomes() {
    installed_cursor_paired_handoff("cursor-persist", "persist", false, true, false).await;
}

#[cfg(target_os = "linux")]
async fn installed_cursor_paired_handoff(
    mode: &str,
    topology: &str,
    project_scope: bool,
    no_original: bool,
    full_spool: bool,
) {
    use crate::host::async_runtime::{
        AsyncRuntimeActorConfig, AsyncRuntimeControlConnectionConfig, AsyncRuntimeSessionActor,
        serve_async_runtime_control_listener,
    };
    use crate::runtime::RuntimeLifecycleState;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut fixture = fixture_with_launch_association(mode, None, !no_original, no_original)
        .await
        .expect("installed Cursor requires native evidence");
    let helper = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("mez");
    let home = fixture.directory.join("home");
    let checkout = fixture.directory.join("checkout");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    let mut bootstrap = std::process::Command::new(helper);
    bootstrap.args(["--json", "bootstrap", "cursor"]);
    let vendor_root = if project_scope {
        bootstrap
            .args(["--scope", "project", "--root"])
            .arg(&checkout);
        checkout.join(".cursor")
    } else {
        home.join(".cursor")
    };
    let output = bootstrap.env_clear().env("HOME", &home).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let hooks: serde_json::Value =
        serde_json::from_slice(&std::fs::read(vendor_root.join("hooks.json")).unwrap()).unwrap();
    let creator = fixture.connection.unix_origin().unwrap().identity;
    let uid = crate::runtime::current_effective_uid();
    let (config, runtime_root) = if no_original {
        let config = crate::config::ConfigPaths::from_home(home.clone())
            .root()
            .to_path_buf();
        std::fs::create_dir_all(&config).unwrap();
        fixture.service.set_config_root(config.clone());
        let runtime = fixture.directory.join(format!("mez-{uid}"));
        crate::runtime::ensure_private_socket_directory(&runtime, uid).unwrap();
        (config, runtime)
    } else {
        (fixture.directory.join("config"), fixture.directory.clone())
    };
    use crate::storage::registry::{SessionRecord, SessionRegistry};
    let registry = SessionRegistry::new(runtime_root.clone(), uid);
    let original = runtime_root.join("control.sock");
    let preexisting_home = no_original.then_some(&home);
    let spool = crate::integrations::harness_pairing::spool_directory(
        &config,
        uid,
        creator.process_id,
        creator.start_token,
    );
    let launch = serde_json::json!({
        "command": hooks["hooks"]["sessionStart"][0]["command"],
        "checkout": checkout,
        "preexisting_home": preexisting_home,
        "runtime_parent": fixture.directory,
        "event": {
            "hook_event_name": "sessionStart",
            "session_id": "worker-claim",
            "conversation_id": "worker-claim",
            "is_background_agent": true,
            "prompt": "PRIVATE-CURSOR-FIXTURE",
        },
    })
    .to_string();

    let mut neutral = [0];
    let send_start = async |socket: &mut tokio::net::UnixStream| {
        socket.write_all(&[9]).await.unwrap();
        socket
            .write_u32(launch.len().try_into().unwrap())
            .await
            .unwrap();
        socket.write_all(launch.as_bytes()).await.unwrap();
        let mut neutral = [0];
        tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut neutral))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(neutral, [1]);
    };
    if full_spool {
        use crate::integrations::harness_pairing::{SpoolAppendError, write_spool_payload};
        let append = |value: serde_json::Value| {
            write_spool_payload(
                &config,
                uid,
                creator.process_id,
                creator.start_token,
                &value,
            )
        };
        // Real append ordering: Start, distinct generations, then Stop for
        // the last generation. No hook has run to create a relink worker.
        append(serde_json::json!({"external_session_id":"worker-claim","event":"sessionStart"}))
            .unwrap();
        for generation in 0..62 {
            append(serde_json::json!({"external_session_id":"worker-claim","event":"beforeSubmitPrompt","generation_id":format!("queued-{generation}")})).unwrap();
        }
        let stop = serde_json::json!({"external_session_id":"worker-claim","event":"stop","generation_id":"queued-61","status":"completed","loop_count":17});
        append(stop.clone()).unwrap();
        assert!(matches!(append(stop), Err(SpoolAppendError::Full)));
    } else if project_scope {
        seed_idle_cursor_capacity(&mut fixture).await;
        // An excess Start at the FIFO head must not prevent the Stop and
        // End for already-admitted sessions from reaching the receiver.
        for observation in [
            serde_json::json!({"external_session_id":"capacity-overflow","event":"sessionStart"}),
            serde_json::json!({"external_session_id":"worker-claim","event":"stop","generation_id":"capacity-turn","status":"completed","loop_count":19}),
            serde_json::json!({"external_session_id":"capacity-0","event":"sessionEnd"}),
        ] {
            crate::integrations::harness_pairing::write_spool_payload(
                &config,
                uid,
                creator.process_id,
                creator.start_token,
                &observation,
            )
            .unwrap();
        }
    } else {
        send_start(&mut fixture.socket).await;
        let queued = crate::integrations::harness_pairing::read_spool_payloads(
            &config,
            uid,
            creator.process_id,
            creator.start_token,
        )
        .unwrap();
        assert_eq!(queued.len(), 1);
        assert!(!queued[0].1.to_string().contains("PRIVATE-CURSOR-FIXTURE"));
    }

    if no_original {
        let session = fixture.service.session();
        registry
            .upsert(SessionRecord::from_session(
                session,
                original.clone(),
                100,
                None,
            ))
            .unwrap();
    }
    let receiver_fault = full_spool.then(|| {
        use crate::runtime::control::cursor_paired::CursorIdentityReadFault;
        let stage = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        fixture
            .service
            .control
            .cursor_paired_mut()
            .identity_read_fault = Some(CursorIdentityReadFault {
            daemon_pid: creator.process_id,
            stage: stage.clone(),
        });
        stage
    });
    let read_queue = || {
        crate::integrations::harness_pairing::read_spool_payloads(
            &config,
            uid,
            creator.process_id,
            creator.start_token,
        )
        .unwrap()
    };
    let original_queue = receiver_fault.as_ref().map(|_| read_queue());
    let service = std::mem::replace(&mut fixture.service, RuntimeServiceFixture::new().build());
    let (handle, actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let actor = tokio::spawn(actor.run());
    let listener = serve_async_runtime_control_listener(
        &fixture.listener,
        &handle,
        AsyncRuntimeControlConnectionConfig::new(8192, uid).unwrap(),
        |_, state| {
            matches!(
                state,
                RuntimeLifecycleState::Stopping | RuntimeLifecycleState::Killed
            )
        },
    );
    let delivery = async {
        let delivered = tokio::time::timeout(Duration::from_secs(8), async {
            if full_spool || project_scope {
                send_start(&mut fixture.socket).await;
            }
            if let (Some(stage), Some(original_queue)) = (&receiver_fault, &original_queue) {
                use std::sync::atomic::Ordering::SeqCst;
                assert_eq!(original_queue.len(), 64);
                for (blocked, resume) in [(2, 3), (5, 6)] {
                    while stage.load(SeqCst) != blocked {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    assert_eq!(&read_queue(), original_queue);
                    stage.store(resume, SeqCst);
                }
            }
            loop {
                let pending = std::fs::read_dir(&spool).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "json")
                });
                if !pending {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        handle.shutdown().await.unwrap();
        delivered
    };
    let (served, delivered) = tokio::join!(listener, delivery);
    fixture.service = actor.await.unwrap().service;
    assert!(served.unwrap() >= 2);
    delivered.expect("relink did not clear the queued callback");
    let rows = fixture.service.external_agent_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["external_session_id"], "worker-claim");
    assert_eq!(rows[0]["no_original"], no_original);
    assert_eq!(
        rows[0]["pairing_state"],
        if no_original {
            "no-original"
        } else {
            "paired-original"
        }
    );
    assert_eq!(rows[0]["topology"], topology);
    assert_eq!(rows[0]["usage_coverage"], "unavailable-counter-schema");
    assert_eq!(rows[0]["controls"], serde_json::json!([]));
    let source_id = rows[0]["paired_source_id"].as_str().unwrap().to_owned();
    let fences = config
        .join("harness-pairing")
        .join("cursor-sources")
        .join(format!(
            "{uid}-{}-{}",
            creator.process_id, creator.start_token
        ));
    if full_spool {
        use crate::integrations::harness_pairing::diagnostic_path;
        assert_eq!(rows[0]["status"], "ready");
        assert_eq!(rows[0]["stop_loop_count"], 17);
        let state_path = fences.join(format!("{source_id}.json"));
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state_path).unwrap()).unwrap();
        assert_eq!(saved["sequence"], 63);
        let codes = std::fs::read_to_string(diagnostic_path(
            &config,
            uid,
            creator.process_id,
            creator.start_token,
        ))
        .unwrap();
        assert!(codes.lines().any(|code| code == "spool-overflow"));
        assert!(!codes.lines().any(|code| code == "spool-gap"));
    }

    if project_scope {
        assert_eq!(rows[0]["status"], "ready");
        assert_eq!(rows[0]["stop_loop_count"], 19);
        let records: Vec<serde_json::Value> = std::fs::read_dir(&fences)
            .unwrap()
            .map(|entry| {
                serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
            })
            .collect();
        assert_eq!(
            records.len(),
            128,
            "the overflow Start must not create a fence"
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record["ended"] == true)
                .count(),
            1
        );
        let diagnostic = crate::integrations::harness_pairing::diagnostic_path(
            &config,
            uid,
            creator.process_id,
            creator.start_token,
        );
        assert!(
            std::fs::read_to_string(diagnostic)
                .unwrap()
                .lines()
                .any(|code| code == "spool-gap")
        );

        // Model additional retired claims without replaying hook processes.
        // Keep one free slot for other-claim; the next Start must be rejected.
        for index in 0..255 - records.len() {
            std::fs::File::create(fences.join(format!("{index:064x}.json"))).unwrap();
        }
        // Leave room for the first real prompt on the successor, but not a
        // second generation. Stop for the admitted generation must still work.
        let state = fences.join(format!("{source_id}.json"));
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        saved["seen_generations"] = serde_json::json!(
            (0..4095)
                .map(|i| format!("retired-{i}"))
                .collect::<Vec<_>>()
        );
        std::fs::write(state, saved.to_string()).unwrap();
    }

    // Lose the original endpoint without terminating the worker. The successor
    // runs in a separate process and has no pane process for this source.
    let successor = runtime_root.join("successor.sock");
    std::fs::remove_file(original).unwrap();
    let checkpoint = fixture.directory.join("checkpoint.sock");
    let checkpoints = tokio::net::UnixListener::bind(&checkpoint).unwrap();
    let mut successor_process = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::control::external_enrollment::tests::cursor_installed::cursor_successor_process_fixture",
            "--ignored",
            "--quiet",
        ])
        .env("MEZ_TEST_CURSOR_CHECKPOINT", checkpoint)
        .env("MEZ_TEST_CURSOR_SUCCESSOR", &successor)
        .env("MEZ_TEST_CURSOR_CONFIG", &config)
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (mut checkpoints, _) = tokio::time::timeout(Duration::from_secs(8), checkpoints.accept())
        .await
        .expect("successor did not publish its listener and registry record")
        .unwrap();
    let successor_pid = successor_process.id().unwrap();
    assert_ne!(successor_pid, std::process::id());
    {
        let delivered = tokio::time::timeout(Duration::from_secs(8), async {
            for (event, mut payload) in [
                (
                    "beforeSubmitPrompt",
                    serde_json::json!({
                        "conversation_id": "worker-claim", "generation_id": "worker-turn",
                    }),
                ),
                (
                    "beforeSubmitPrompt",
                    serde_json::json!({
                        "conversation_id": "worker-claim", "generation_id": "overflow-turn",
                    }),
                ),
                (
                    "sessionStart",
                    serde_json::json!({
                        "session_id": "other-claim", "conversation_id": "other-claim",
                    }),
                ),
                (
                    "sessionStart",
                    serde_json::json!({
                        "session_id": "overflow-claim", "conversation_id": "overflow-claim",
                    }),
                ),
                (
                    "stop",
                    serde_json::json!({
                        "conversation_id": "worker-claim", "generation_id": "worker-turn",
                        "status": "completed", "loop_count": 0,
                    }),
                ),
                (
                    "sessionEnd",
                    serde_json::json!({
                        "session_id": "other-claim", "conversation_id": "other-claim",
                        "reason": "completed",
                    }),
                ),
            ] {
                let overflow = payload["session_id"] == "overflow-claim"
                    || payload["generation_id"] == "overflow-turn";
                if overflow && !project_scope {
                    continue;
                }
                payload["hook_event_name"] = event.into();
                let launch = serde_json::json!({
                    "command": hooks["hooks"][event][0]["command"],
                    "checkout": checkout,
                    "preexisting_home": preexisting_home,
                    "runtime_parent": fixture.directory,
                    "event": payload,
                })
                .to_string();
                fixture.socket.write_all(&[9]).await.unwrap();
                fixture
                    .socket
                    .write_u32(launch.len().try_into().unwrap())
                    .await
                    .unwrap();
                fixture.socket.write_all(launch.as_bytes()).await.unwrap();
                fixture.socket.read_exact(&mut neutral).await.unwrap();
                assert_eq!(neutral, [1]);
                while std::fs::read_dir(&spool).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "json")
                }) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                if overflow {
                    let diagnostic = crate::integrations::harness_pairing::diagnostic_path(
                        &config,
                        uid,
                        creator.process_id,
                        creator.start_token,
                    );
                    let codes = std::fs::read_to_string(diagnostic).unwrap();
                    assert!(codes.lines().any(|code| code == "spool-gap"), "{codes}");
                }
            }
        })
        .await;
        delivered.expect("successor did not settle the queued callbacks");
    }
    assert!(fixture.service.external_agent_rows().is_empty());
    checkpoints.write_u8(1).await.unwrap();
    let rows: Vec<serde_json::Value> = tokio::time::timeout(Duration::from_secs(5), async {
        let count = checkpoints.read_u32().await.unwrap() as usize;
        assert!(count <= 8192);
        let mut buffer = vec![0; count];
        checkpoints.read_exact(&mut buffer).await.unwrap();
        serde_json::from_slice(&buffer).unwrap()
    })
    .await
    .expect("successor rows unavailable");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["external_session_id"], "worker-claim");
    assert_eq!(rows[0]["paired_source_id"], source_id.as_str());
    assert_eq!(
        rows[0]["paired_current_server"]
            .as_str()
            .unwrap()
            .split(':')
            .next(),
        Some(successor_pid.to_string().as_str()),
    );
    assert_eq!(rows[0]["pairing_state"], "rehomed");
    assert_eq!(rows[0]["pairing_generation"], 2);
    assert_eq!(rows[0]["observer_epoch"], 2);
    assert_eq!(rows[0]["status"], "ready");
    assert_eq!(rows[0]["stop_loop_count"], 0);

    // Exit the exact native creator without a sessionEnd for the surviving
    // session or a successor pane exit.
    // The original shell owns and reaps this child; EOF alone is not evidence
    // that the process incarnation is gone.
    fixture.socket.write_all(&[2]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while crate::integrations::harness_pairing::process_matches_identity(
            creator.process_id,
            creator.start_token,
        ) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the native creator did not exit and get reaped");
    checkpoints.write_u8(2).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), successor_process.wait())
            .await
            .expect("successor did not exit")
            .unwrap()
            .success()
    );
}

/// Self-executing successor with a production control listener and a separate
/// test-only checkpoint socket. Callback admission never uses the checkpoint.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "self-executing installed Cursor successor"]
async fn cursor_successor_process_fixture() {
    use crate::host::async_runtime::{
        AsyncRuntimeActorConfig, AsyncRuntimeControlConnectionConfig, AsyncRuntimeSessionActor,
        serve_async_runtime_control_listener,
    };
    use crate::runtime::RuntimeLifecycleState;
    use crate::storage::registry::{SessionRecord, SessionRegistry};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some(checkpoint) = std::env::var_os("MEZ_TEST_CURSOR_CHECKPOINT") else {
        return;
    };
    let socket = std::path::PathBuf::from(std::env::var_os("MEZ_TEST_CURSOR_SUCCESSOR").unwrap());
    let config = std::path::PathBuf::from(std::env::var_os("MEZ_TEST_CURSOR_CONFIG").unwrap());
    let uid = crate::runtime::current_effective_uid();
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    crate::runtime::enable_unix_writer_credentials(listener.as_raw_fd()).unwrap();
    let mut service = RuntimeServiceFixture::new()
        .control_socket(&socket)
        .created_at_unix_seconds(200)
        .build();
    service.set_config_root(config);
    SessionRegistry::new(socket.parent().unwrap().to_path_buf(), uid)
        .upsert(SessionRecord::from_session(
            service.session(),
            socket,
            200,
            None,
        ))
        .unwrap();
    let (handle, actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let actor = tokio::spawn(actor.run());
    let mut checkpoints = tokio::net::UnixStream::connect(checkpoint).await.unwrap();
    let listener = serve_async_runtime_control_listener(
        &listener,
        &handle,
        AsyncRuntimeControlConnectionConfig::new(8192, uid).unwrap(),
        |_, state| {
            matches!(
                state,
                RuntimeLifecycleState::Stopping | RuntimeLifecycleState::Killed
            )
        },
    );
    let stop = async {
        assert_eq!(checkpoints.read_u8().await.unwrap(), 1);
        handle.shutdown().await.unwrap();
    };
    let (served, ()) = tokio::join!(listener, stop);
    assert!(served.unwrap() >= 2);
    let mut service = actor.await.unwrap().service;
    let rows = serde_json::to_vec(&service.external_agent_rows()).unwrap();
    checkpoints
        .write_u32(rows.len().try_into().unwrap())
        .await
        .unwrap();
    checkpoints.write_all(&rows).await.unwrap();
    assert_eq!(checkpoints.read_u8().await.unwrap(), 2);
    service.cleanup_cursor_paired();
    assert!(service.external_agent_rows().is_empty());
    assert!(!service.cursor_paired_cleanup_needed());
}

#[cfg(target_os = "linux")]
async fn seed_idle_cursor_capacity(fixture: &mut Fixture) {
    use super::cursor_pairing::{
        paired_dispatch_after_lock_contention, publish_route, spawn_origin_helper,
    };
    use crate::integrations::harness_pairing;

    let creator = fixture.connection.unix_origin().unwrap().identity;
    let launch = harness_pairing::observed_launch_envelope(creator.process_id)
        .unwrap()
        .unwrap();
    publish_route(fixture, &fixture.service, 1, Some(&launch.token));
    let (mut writer, _socket) = spawn_origin_helper(fixture).await.unwrap();
    let mut params = serde_json::json!({
        "launch_token": launch.token,
        "server_instance": launch.original_server,
        "pairing_generation": 1,
        "event": "sessionStart",
    });
    for session in (0..127)
        .map(|index| format!("capacity-{index}"))
        .chain(["worker-claim".into()])
    {
        params["external_session_id"] = session.into();
        let reply = paired_dispatch_after_lock_contention(
            &mut fixture.service,
            &mut writer,
            params.clone(),
        )
        .await;
        assert_eq!(reply["result"]["registered"], true, "{reply}");
    }
    params["event"] = "beforeSubmitPrompt".into();
    params["generation_id"] = "capacity-turn".into();
    let reply =
        paired_dispatch_after_lock_contention(&mut fixture.service, &mut writer, params).await;
    assert_eq!(reply["result"]["changed"], true, "{reply}");
    assert_eq!(fixture.service.cleanup_cursor_paired_at(u64::MAX), 128);
    assert!(fixture.service.external_agent_rows().is_empty());
}

/// Bare bootstrap twice in an isolated HOME then ordinary creator execution of
/// exact installed hooks admits only its native source. Prompt/Stop generations
/// repaint observational status; missing, zero and unsupported IDE/SDK expense
/// shapes never become bills. Duplicate/stale responses, Stops and ends stay
/// inert across model/generation changes, and exact
/// sessionEnd retires without a role grant or vendor continuation decision.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires freshly built sibling mez binary; installed Cursor native helper qualification"]
async fn external_cursor_installed_hooks_admit_and_retire_without_launcher() {
    use crate::host::async_runtime::{
        AsyncRuntimeActorConfig, AsyncRuntimeControlConnectionConfig, AsyncRuntimeSessionActor,
        serve_async_runtime_control_connection_loop,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Some(mut fixture) = fixture("hold").await else {
        panic!("installed Cursor requires native evidence");
    };
    let helper = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("mez");
    let home = fixture.directory.join("home");
    std::fs::create_dir(&home).unwrap();
    let vendor = home.join(".cursor");
    for result in ["installed", "unchanged"] {
        let output = std::process::Command::new(&helper)
            .args(["--json", "bootstrap", "cursor"])
            .env_clear()
            .env("HOME", &home)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["result"], result);
        assert_eq!(report["usage"], "unavailable-counter-schema");
        assert_eq!(report["manifest_revision"], 2);
    }
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(vendor.join("hooks.json")).unwrap()).unwrap();
    let usage = fixture.directory.join("usage.sqlite");
    fixture
        .service
        .set_token_usage_store(crate::storage::token_usage::TokenUsageStore::new(&usage));
    let service = std::mem::replace(&mut fixture.service, RuntimeServiceFixture::new().build());
    let (handle, actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let task = tokio::spawn(actor.run());
    for (index, (event, generation, status)) in [
        ("sessionStart", "a", "completed"),
        ("sessionStart", "a", "completed"),
        ("beforeSubmitPrompt", "a", "completed"),
        ("preCompact", "a", "completed"),
        ("postToolUse", "a", "completed"),
        ("afterAgentResponse", "a", "completed"),
        ("afterAgentResponse", "a", "completed"),
        ("stop", "a", "completed"),
        ("stop", "a", "completed"),
        ("beforeSubmitPrompt", "b", "completed"),
        ("afterAgentResponse", "a", "completed"),
        ("stop", "a", "error"),
        ("stop", "b", "aborted"),
        ("beforeSubmitPrompt", "c", "completed"),
        ("afterAgentResponse", "c", "completed"),
        ("stop", "c", "error"),
        ("postToolUse", "c", "completed"),
        ("sessionEnd", "c", "error"),
        ("sessionEnd", "c", "error"),
    ]
    .into_iter()
    .enumerate()
    {
        let command = document["hooks"][event][0]["command"].as_str().unwrap();
        // These are deliberately unsupported sample shapes, not a claim that
        // any ordinary Cursor CLI release emits SDK/IDE expense fields.
        let mut payload = serde_json::json!({"hook_event_name":event,"session_id":"session-a","conversation_id":"session-a","generation_id":generation,"status":status,"loop_count":index % 6,"reason":"user_close","prompt":"PRIVATE","text":"PRIVATE","transcript_path":"PRIVATE","user_email":"PRIVATE","model":format!("PRIVATE-SELECTED-{generation}"),"model_id":format!("PRIVATE-MODEL-{generation}"),"provider":"PRIVATE-PROVIDER","request_id":format!("PRIVATE-REQUEST-{generation}"),"context_tokens":999});
        match index % 4 {
            0 => {} // Missing counters are unavailable, not a report of zero.
            1 => {
                payload["usage"] = serde_json::json!({"input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0})
            }
            2 => {
                payload["input_tokens"] = 11.into();
                payload["output_tokens"] = 7.into();
                payload["cache_read_tokens"] = 5.into();
                payload["cache_write_tokens"] = 3.into();
            }
            _ => {
                payload["usage"] = serde_json::json!({"inputTokens":11,"outputTokens":7,"cacheReadTokens":5,"cacheWriteTokens":3,"totalTokens":26,"reasoningTokens":2})
            }
        }
        let launch = serde_json::json!({"command":command,"event":payload}).to_string();
        fixture.socket.write_all(&[9]).await.unwrap();
        fixture
            .socket
            .write_all(&u32::try_from(launch.len()).unwrap().to_be_bytes())
            .await
            .unwrap();
        fixture.socket.write_all(launch.as_bytes()).await.unwrap();
        let (mut socket, _) =
            tokio::time::timeout(Duration::from_secs(5), fixture.listener.accept())
                .await
                .unwrap()
                .unwrap();
        let mut connection = ControlConnectionState::new(true, false);
        serve_async_runtime_control_connection_loop(
            &mut socket,
            &handle,
            &mut connection,
            AsyncRuntimeControlConnectionConfig::new(8192, crate::runtime::current_effective_uid())
                .unwrap(),
            |served, _| served >= 1,
        )
        .await
        .unwrap();
        assert!(!connection.initialized());
        assert!(connection.caller_client_id().is_none());
        assert!(connection.unix_origin().unwrap().writer_confirmed());
        let mut neutral = [0];
        tokio::time::timeout(
            Duration::from_secs(10),
            fixture.socket.read_exact(&mut neutral),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(neutral, [1]);
    }
    handle.shutdown().await.unwrap();
    fixture.service = task.await.unwrap().service;
    let registry = fixture.service.control.external_agents();
    assert_eq!(registry.bindings.len(), 1);
    let binding = registry.bindings.values().next().unwrap();
    assert_eq!(binding.harness, "cursor");
    assert!(binding.retired);
    let source = binding.enrollment.as_ref().unwrap();
    assert!(source.usage_owner_is_durable);
    assert!(source.producer.matches_parent(
        fixture.connection.unix_origin().unwrap().uid(),
        fixture.connection.unix_origin().unwrap().identity
    ));
    let presentation = binding
        .registration
        .as_ref()
        .unwrap()
        .presentation
        .as_ref()
        .unwrap();
    assert_eq!(presentation.sequence, 6);
    assert_eq!(presentation.state, "failed");
    assert!(registry.enrollments.pending.is_empty());
    assert!(fixture.service.external_agent_rows().is_empty());
    let database = rusqlite::Connection::open(usage).unwrap();
    assert_eq!(
        database
            .query_row("SELECT count(*) FROM token_usage_events", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        database
            .query_row("SELECT count(*) FROM external_usage_sources", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}
