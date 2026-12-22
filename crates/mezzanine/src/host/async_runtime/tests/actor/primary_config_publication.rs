//! Connected primary-file publication tests for the actor's ordered writer.

use super::super::*;
use crate::control::{decode_control_frame, encode_control_body};

/// A queued generic mutation may apply in memory, but its stale disk preimage
/// cannot authorize replacement of a newer typed search edit.
#[tokio::test(flavor = "current_thread")]
async fn deferred_primary_write_preserves_newer_search_edit() {
    let root = std::env::temp_dir().join(format!(
        "mez-primary-publication-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("config.toml");
    let original = "[history]\nlines = 10\n";
    std::fs::write(&path, original).unwrap();
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    service.set_config_root(root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: original.into(),
        }])
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let sibling = root.join("config.yaml");
        let sibling_text =
            "search:\n  default_profile: work\n  profiles:\n    work:\n      backend: duckduckgo\n";
        std::fs::write(&sibling, sibling_text).unwrap();
        let wrong_target = serde_json::json!({
            "jsonrpc": "2.0", "id": "sibling", "method": "config/set",
            "params": {"path": "history.lines", "value": 8,
                "persist": {"scope": "user", "path": sibling},
                "idempotency_key": "alternate-primary"}
        });
        let refusal = handle
            .handle_control_input_for_connection(
                encode_control_body(&wrong_target.to_string()),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&refusal.output, 4096).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("active primary")
        );
        let reload = handle
            .handle_control_input_for_connection(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"reload-original-primary"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["result"]["applied"], true, "{body}");
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), sibling_text);

        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": "history", "method": "config/set",
            "params": {"path": "history.lines", "value": 7,
                "persist": {"scope": "user", "path": path},
                "idempotency_key": "history-before-search"}
        });
        let result = handle
            .handle_control_input_for_connection(
                encode_control_body(&frame.to_string()),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["result"]["applied"], true, "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let updated = format!(
            "{original}[search]\ndefault_profile = 'work'\n[search.profiles.work]\nbackend = 'duckduckgo'\n"
        );
        crate::config::write_search_config_file(&path, Some(original), &updated).unwrap();
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!((report.drained, report.completed, report.failed), (1, 0, 1));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
        handle.shutdown().await.unwrap();
    };
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await;
    std::fs::remove_dir_all(root).unwrap();
    let ((), exit) = result.unwrap();
    assert_eq!(exit.service.terminal_history_limit(), 7);
    assert!(exit.service.legacy_search_available_for_tests());
}

/// Full asynchronous reservation capacity must refuse a fresh reload without
/// reading the primary candidate or losing the next frame on the connection.
#[tokio::test(flavor = "current_thread")]
async fn plain_reload_refuses_full_reservations_before_projection() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    let connection = ControlConnectionState::trusted_existing_client(primary);
    // Use the real reservation path without starting these preparation jobs.
    let mut filled = false;
    for index in 0..=4096 {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":"held","method":"config/reload","params":{{"idempotency_key":"held-{index}"}}}}"#
        );
        match service.prepare_runtime_snapshot_control_async_work(&body, &connection) {
            Some(Ok(_)) => {}
            Some(Err(body)) => {
                assert!(body.contains("asynchronous idempotency capacity unavailable"));
                filled = true;
                break;
            }
            None => panic!("reload must use async admission"),
        }
    }
    assert!(filled);
    let generation = service.session().config_generation;
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let mut input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"fresh","method":"config/reload","params":{"idempotency_key":"fresh"}}"#,
        );
        input.extend(encode_control_body(r#"{"jsonrpc":"2.0","id":"read","method":"config/get","params":{"path":"audit.enabled"}}"#));
        let response = handle
            .handle_control_input_for_connection(input, 4096, connection)
            .await
            .unwrap();
        let (first, offset) = decode_control_frame(&response.output, 4096).unwrap();
        assert!(
            first.contains("asynchronous idempotency capacity unavailable"),
            "{first}"
        );
        let (second, _) = decode_control_frame(&response.output[offset..], 4096).unwrap();
        let second: serde_json::Value = serde_json::from_str(&second).unwrap();
        assert_eq!(second["id"], "read");
        assert!(second["result"].is_object(), "{second}");
        handle.shutdown().await.unwrap();
    };
    let (_, exit) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .unwrap();
    assert_eq!(exit.service.session().config_generation, generation);
    assert!(exit.service.legacy_search_available_for_tests());
}
