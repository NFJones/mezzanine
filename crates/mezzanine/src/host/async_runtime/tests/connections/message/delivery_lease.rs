//! Real listener, one socket slot: the next welcome witnesses prior cleanup.
use super::*;
use crate::protocol::message::{decode_mmp_frame, encode_mmp_body};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn read(stream: &mut UnixStream) -> Value {
    // Welcome and the first automatic delivery may be coalesced.
    let mut bytes = Vec::new();
    while bytes.len() < 4096 {
        bytes.push(stream.read_u8().await.unwrap());
        if let Ok((body, _)) = decode_mmp_frame(&bytes, 4096) {
            return serde_json::from_str(&body).unwrap();
        }
    }
    panic!("oversized fixture response")
}

async fn request(stream: &mut UnixStream, mut body: Value) -> Value {
    body["protocol"] = json!("mmp/1");
    stream
        .write_all(&encode_mmp_body(&body.to_string()))
        .await
        .unwrap();
    read(stream).await
}

fn hello() -> Value {
    json!({"type":"hello","delivery_lease":{"version":1}})
}

fn resume(welcome: &Value) -> Value {
    json!({"type":"hello","delivery_lease":{"version":1,"resume":welcome["delivery_lease"]["capability"]}})
}

#[tokio::test(flavor = "current_thread")]
async fn leased_delivery_preserves_occurrence_across_disconnect_and_lost_ack() {
    let path = std::env::temp_dir().join(format!("mez-lease-{:016x}.sock", rand::random::<u64>()));
    let listener = UnixListener::bind(&path).unwrap();
    let mut service = test_service();
    let sender = service
        .message_service_mut()
        .register_agent(None, None, "sender", vec![]);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let clients = async {
        let mut peer = UnixStream::connect(&path).await.unwrap();
        let welcome = request(&mut peer, hello()).await;
        assert_eq!(welcome["delivery_lease"]["version"], 1);
        let recipient = &welcome["delivery_lease"]["recipient"];
        assert_ne!(recipient, &welcome["identity"]["agent_id"]);
        let send = |id: &str| {
            encode_mmp_body(&json!({"protocol":"mmp/1","type":"send","id":id,"time":"message:test","sender":{"agent_id":sender.agent_id.to_string(),"role":"sender"},"recipient":{"agent_id":recipient},"scope":"session","correlation_id":null,"ttl_ms":null,"content_type":"text/plain; charset=utf-8","payload":"one"}).to_string())
        };
        let connection = MessageConnection {
            agent_id: Some(sender.agent_id.clone()),
            delivery_cursor: None,
        };
        let result = handle
            .handle_message_input(send("original"), 4096, connection.clone(), 11)
            .await
            .unwrap();
        assert!(
            String::from_utf8(result.output)
                .unwrap()
                .contains("accepted")
        );
        let first = read(&mut peer).await;
        assert_eq!(first["messages"][0]["envelope"]["id"], "original");
        drop(peer);
        let mut next = UnixStream::connect(&path).await.unwrap();
        for body in [
            r#"{"protocol":"mmp/1","type":"hello","type":"send","delivery_lease":{"version":1}}"#,
            r#"{"protocol":"mmp/1","type":"hello","delivery_lease":{"version":2,"version":1}}"#,
        ] {
            next.write_all(&encode_mmp_body(body)).await.unwrap();
            assert_eq!(read(&mut next).await["type"], "error");
        }
        assert_eq!(
            request(
                &mut next,
                json!({"type":"hello","delivery_lease":{"version":2}})
            )
            .await["type"],
            "error"
        );
        let result = handle
            .handle_message_input(send("while-detached"), 4096, connection, 12)
            .await
            .unwrap();
        assert!(
            !String::from_utf8(result.output)
                .unwrap()
                .contains("\"status\":\"accepted\"")
        );
        // Simulate loss of the welcome: discard every field of the response
        // and reconnect using only the originally retained credential.
        assert_eq!(
            request(&mut next, resume(&welcome)).await["type"],
            "welcome"
        );
        drop(next);
        let mut next = UnixStream::connect(&path).await.unwrap();
        let second = request(&mut next, resume(&welcome)).await;
        assert_ne!(
            welcome["identity"]["agent_id"],
            second["identity"]["agent_id"]
        );
        assert_eq!(second["delivery_lease"]["recipient"], *recipient);
        let replay = read(&mut next).await;
        assert_eq!(replay, first);
        assert_eq!(
            request(&mut next, json!({"type":"delivery/confirm","generation":3})).await["type"],
            "confirmed"
        );
        let mut committed = std::collections::HashSet::new();
        assert!(committed.insert(replay["messages"][0]["envelope"]["id"].clone()));
        drop(next); // application committed; ACK never reached the daemon
        let mut third = UnixStream::connect(&path).await.unwrap();
        assert_eq!(request(&mut third, resume(&welcome)).await["type"], "error");
        let last = request(&mut third, resume(&second)).await;
        assert_eq!(last["delivery_lease"]["generation"], 4);
        let replay = read(&mut third).await;
        assert_eq!(replay, first);
        assert!(!committed.insert(replay["messages"][0]["envelope"]["id"].clone()));
        let sequence = replay["messages"][0]["sequence"].as_u64().unwrap();
        assert_eq!(
            request(&mut third, json!({"type":"ack","sequence":sequence+1})).await["type"],
            "error"
        );
        for _ in 0..2 {
            assert_eq!(
                request(&mut third, json!({"type":"ack","sequence":sequence})).await["last_sequence"],
                sequence
            );
        }
        assert_eq!(
            request(&mut third, json!({"type":"transport/receive","limit":1})).await["messages"],
            json!([])
        );
        assert_eq!(
            request(&mut third, json!({"type":"delivery/release"})).await["type"],
            "released"
        );
        assert_eq!(third.read(&mut [0]).await.unwrap(), 0);
        drop(third);
        let mut fourth = UnixStream::connect(&path).await.unwrap();
        assert_eq!(request(&mut fourth, resume(&last)).await["type"], "error");
        assert_eq!(
            request(&mut fourth, json!({"type":"hello"})).await["type"],
            "welcome"
        );
    };
    let server = async {
        serve_async_runtime_message_listener_concurrent(
            &listener,
            &handle,
            AsyncRuntimeMessageConnectionConfig::new(4096, 10).unwrap(),
            10,
            1,
            |n, _| n >= 5,
        )
        .await
        .unwrap();
        handle.shutdown().await.unwrap();
    };
    let run = async { tokio::join!(Box::pin(clients), Box::pin(server), Box::pin(actor.run())) };
    let result = tokio::time::timeout(Duration::from_secs(10), run).await;
    std::fs::remove_file(path).unwrap();
    let (_, _, exit) = result.unwrap();
    assert_eq!(
        exit.service.message_service().discover_agents(),
        vec![sender]
    );
}

/// Fill all detached slots behind a single connection permit. A normal hello
/// still works; expiry must free the ledger owners without another resume.
#[tokio::test(flavor = "current_thread")]
async fn delivery_lease_timeout_reclaims_capacity_and_rejects_foreign_authority() {
    let path = std::env::temp_dir().join(format!("mez-cap-{:016x}.sock", rand::random::<u64>()));
    let listener = UnixListener::bind(&path).unwrap();
    let mut foreign = Value::Null;
    for first_daemon in [true, false] {
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
            .build()
            .unwrap();
        let clients = async {
            let mut stream = UnixStream::connect(&path).await.unwrap();
            if first_daemon {
                foreign = request(&mut stream, hello()).await;
                assert_eq!(foreign["type"], "welcome");
                return;
            }
            assert_eq!(
                request(&mut stream, resume(&foreign)).await["type"],
                "error"
            );
            let first = request(&mut stream, hello()).await;
            assert_eq!(first["type"], "welcome");
            drop(stream);
            for _ in 1..128 {
                let mut stream = UnixStream::connect(&path).await.unwrap();
                assert_eq!(request(&mut stream, hello()).await["type"], "welcome");
            }
            let mut sibling = UnixStream::connect(&path).await.unwrap();
            assert_eq!(request(&mut sibling, hello()).await["type"], "error");
            let mut scoped = resume(&first);
            scoped["scope"] = json!("project");
            assert_eq!(request(&mut sibling, scoped).await["type"], "error");
            let plain = request(&mut sibling, json!({"type":"hello"})).await;
            assert_eq!(plain["type"], "welcome");
            assert_ne!(
                plain["identity"]["agent_id"],
                first["delivery_lease"]["recipient"]
            );
            assert_eq!(request(&mut sibling, resume(&first)).await["type"], "error");
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            tokio::task::yield_now().await;
            tokio::time::resume();
            drop(sibling);
            let mut stream = UnixStream::connect(&path).await.unwrap();
            assert_eq!(request(&mut stream, resume(&first)).await["type"], "error");
            let fresh = request(&mut stream, hello()).await;
            assert_eq!(fresh["type"], "welcome");
            assert_ne!(
                fresh["delivery_lease"]["recipient"],
                first["delivery_lease"]["recipient"]
            );
        };
        let server = async {
            let count = if first_daemon { 1 } else { 130 };
            serve_async_runtime_message_listener_concurrent(
                &listener,
                &handle,
                AsyncRuntimeMessageConnectionConfig::new(4096, 10).unwrap(),
                10,
                1,
                |n, _| n >= count,
            )
            .await
            .unwrap();
            handle.shutdown().await.unwrap();
        };
        let run =
            async { tokio::join!(Box::pin(clients), Box::pin(server), Box::pin(actor.run())) };
        let (_, _, exit) = tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .unwrap();
        assert!(!exit.service.message_service().has_delivery_leases());
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn delivery_lease_live_restore_validates_without_replacing_volatile_ledger() {
    use crate::storage::snapshot::SessionSnapshotPayload;
    let mut service = test_service();
    let mut stale = SessionSnapshotPayload::from_session(service.session());
    stale.message_state = Some(service.message_service().snapshot_state().unwrap());
    let ledger = service.message_service_mut();
    let socket = ledger.register_agent(None, None, "default", vec![]);
    ledger.subscribe(&socket.agent_id).unwrap();
    let (registration, _) = ledger
        .attach_delivery_transport(&socket.agent_id, None, 1)
        .unwrap();
    service
        .restore_message_state_for_restored_snapshot(&stale)
        .unwrap();
    stale.message_state.as_mut().unwrap().schema_version = 99;
    assert!(
        service
            .restore_message_state_for_restored_snapshot(&stale)
            .is_err()
    );
    assert!(
        service
            .message_service()
            .sender_registration_is_current(&registration)
    );
}
