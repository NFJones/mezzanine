//! Product retirement policy against a real ledger with historical expense.

use super::*;
use crate::error::MezErrorKind;
use mez_agent::ModelTokenUsageKey;

fn fixture() -> (TokenUsageStore, ExternalUsageReport) {
    let store = TokenUsageStore::new(
        std::env::temp_dir()
            .join(format!("mez-retired-usage-{}", new_token_usage_event_id()))
            .join("usage.sqlite"),
    );
    let report = ExternalUsageReport {
        owner: "server-owner".into(),
        project: None,
        harness: "codex".into(),
        epoch: "epoch-one".into(),
        event_id: "event-one".into(),
        sequence: 1,
        mode: "delta".into(),
        baseline: false,
        observed_at: 100,
        completion_ms: None,
        model: ModelTokenUsageKey::new("provider", "model"),
        counters: ExternalCounters {
            input_tokens: 10,
            output_tokens: 4,
            reasoning_tokens: Some(2),
            cached_input_tokens: Some(3),
            cache_write_input_tokens: None,
        },
    };
    (store, report)
}

/// Retirement blocks fresh and replay admission, not historical decoding.
/// A seeded old ledger keeps expense, optional coverage and replay tombstones;
/// Gemini-named providers/models under other harnesses remain accepted.
#[test]
fn external_retired_gemini_preserves_history_and_other_providers() {
    let (fresh, mut rejected) = fixture();
    rejected.harness = "gemini".into();
    let key_error = native_accounting_source_key(
        "gemini",
        NativeSourceWitness {
            boot: "01234567-89ab-cdef-0123-456789abcdef",
            uid: 42,
            root: (100, 2),
            producer: (101, 100, 3),
            kind: NativeSourceKind::Socket,
            session: "retired-fixture",
        },
    )
    .unwrap_err();
    assert_eq!(key_error.kind(), MezErrorKind::Forbidden);
    assert_eq!(
        fresh
            .begin_external_request(&rejected.owner, "gemini", &"a".repeat(64), None, 100)
            .unwrap_err()
            .kind(),
        MezErrorKind::Forbidden
    );
    assert_eq!(
        fresh
            .freeze_external_request_report(&rejected, &"a".repeat(64))
            .unwrap_err()
            .kind(),
        MezErrorKind::Forbidden
    );
    for (mode, baseline) in [
        ("delta", false),
        ("cumulative", false),
        ("cumulative", true),
    ] {
        rejected.mode = mode.into();
        rejected.baseline = baseline;
        assert_eq!(
            fresh.ingest_external(&rejected, 100).unwrap_err().kind(),
            MezErrorKind::Forbidden
        );
    }
    assert!(!fresh.path().exists());
    let (store, mut report) = fixture();
    report.project = Some(AccountingProjectId::from_stored(new_token_usage_event_id()).unwrap());
    report.model = ModelTokenUsageKey::new("google", "gemini-fixture");
    store.ingest_external(&report, 100).unwrap();
    let connection = rusqlite::Connection::open(store.path()).unwrap();
    connection.execute_batch("UPDATE token_usage_events SET harness='gemini'; UPDATE external_usage_streams SET harness='gemini';").unwrap();
    drop(connection);
    report.harness = "gemini".into();
    let reopened = TokenUsageStore::new(store.path());
    let before = reopened
        .history_snapshot(100, &[1], &TokenHistoryScope::default())
        .unwrap();
    for (mode, baseline) in [
        ("delta", false),
        ("cumulative", false),
        ("cumulative", true),
    ] {
        report.mode = mode.into();
        report.baseline = baseline;
        assert_eq!(
            reopened.ingest_external(&report, 100).unwrap_err().kind(),
            MezErrorKind::Forbidden
        );
    }
    let after = reopened
        .history_snapshot(100, &[1], &TokenHistoryScope::default())
        .unwrap();
    assert_eq!(before.windows, after.windows);
    let (key, usage) = after.windows[&1].iter().next().unwrap();
    assert_eq!(key.harness, "gemini");
    assert_eq!(key.project, report.project);
    assert_eq!(usage.usage.input_tokens, 10);
    assert_eq!(usage.usage.cached_input_tokens, Some(3));
    let connection = rusqlite::Connection::open(store.path()).unwrap();
    for table in ["external_usage_streams", "external_usage_receipts"] {
        let count: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }
    drop(connection);
    report.harness = "opencode".into();
    report.epoch = "other-source".into();
    report.mode = "delta".into();
    report.baseline = false;
    assert!(reopened.ingest_external(&report, 100).unwrap().applied);
    report.harness = "codex".into();
    report.epoch = "gemini-provider".into();
    report.model.provider = "gemini".into();
    assert!(reopened.ingest_external(&report, 100).unwrap().applied);
    let native = TokenUsageEvent {
        id: "native-gemini-model".into(),
        project: report.project.clone(),
        observed_at_unix_seconds: 100,
        model: report.model.clone(),
        usage: mez_agent::ModelTokenUsage {
            input_tokens: 7,
            ..Default::default()
        },
    };
    reopened.append(&native).unwrap();
    assert_eq!(
        reopened.aggregate_windows(100, &[1]).unwrap()[&1][&report.model].input_tokens,
        7
    );
    std::fs::remove_dir_all(store.path().parent().unwrap()).unwrap();
}
