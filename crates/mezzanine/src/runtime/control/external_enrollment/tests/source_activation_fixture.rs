//! Genuine accepted-source fixture shared only by lifetime worker/actor tests.

use super::*;

/// Establishes real native observation, actual registration and its separately
/// persisted acceptance. Only fixture-owned stores/selectors are inspected; the
/// private reply is never formatted as failure diagnostics.
pub(super) async fn accepted_source() -> Option<(
    Fixture,
    crate::storage::token_usage::TokenUsageStore,
    ExternalEnrollmentWork,
    serde_json::Value,
)> {
    accepted_source_for_harness("pi").await
}

/// Qualifies the selected ordinary source through the same real enrollment and
/// mandatory acceptance publication, without changing a stored owner or binding.
pub(super) async fn accepted_source_for_harness(
    harness: &str,
) -> Option<(
    Fixture,
    crate::storage::token_usage::TokenUsageStore,
    ExternalEnrollmentWork,
    serde_json::Value,
)> {
    let mut fixture = fixture("hold").await?;
    let store = crate::storage::token_usage::TokenUsageStore::new(
        fixture.directory.join("retirement.sqlite"),
    );
    // Match session startup: initialize the schema before enrollment starts.
    store.initialize(current_unix_seconds()).unwrap();
    {
        let database = crate::storage::shared_sqlite::open_shared_database_read_only(store.path())
            .expect("open fixture accounting store without initializing it")
            .expect("fixture accounting store must be initialized before enrollment");
        let sources: i64 = database
            .query_row("SELECT count(*) FROM external_usage_sources", [], |row| {
                row.get(0)
            })
            .expect("initialized fixture source table");
        assert_eq!(sources, 0, "fixture setup must not allocate a source");
    }
    fixture.service.set_token_usage_store(store.clone());
    let mut enrollment = request();
    let mut params: serde_json::Value =
        serde_json::from_str(enrollment.params.as_deref().unwrap()).unwrap();
    params["harness"] = serde_json::json!(harness);
    enrollment.params = Some(params.to_string());
    let work = fixture
        .service
        .prepare_external_enrollment(&enrollment, &fixture.connection)
        .unwrap();
    let native = work.clone();
    let observed = tokio::task::spawn_blocking(move || native.execute_enrollment())
        .await
        .unwrap();
    let native_kind = observed.as_ref().err().map(crate::MezError::kind);
    assert!(
        native_kind.is_none(),
        "external source native observation failed ({harness}): kind={native_kind:?}"
    );
    let body =
        fixture
            .service
            .complete_external_enrollment(work.clone(), observed, &fixture.connection);
    let preparation = work.source_preparation.get();
    let source_present = preparation.is_some();
    let prepared = preparation.is_some_and(|source| source.outcome_is_prepared());
    let granted = preparation.is_some_and(|source| source.admission.get().is_some());
    let actor_rpc_code = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|reply| reply["error"]["code"].as_i64());
    let publication = fixture
        .service
        .begin_external_source_publication(work, body)
        .unwrap_or_else(|_| {
            panic!(
                "external source publication scheduling refused ({harness}): source_present={source_present} prepared={prepared} granted={granted} actor_rpc_code={actor_rpc_code:?}"
            )
        });
    let native = publication.clone();
    let accepted = tokio::task::spawn_blocking(move || native.execute_enrollment())
        .await
        .unwrap();
    let publication_kind = accepted.as_ref().err().map(crate::MezError::kind);
    assert!(
        publication_kind.is_none(),
        "external source publication worker failed ({harness}): kind={publication_kind:?}"
    );
    let ready: serde_json::Value =
        serde_json::from_str(&fixture.service.complete_external_source_publication(
            publication.clone(),
            accepted,
            &fixture.connection,
        ))
        .unwrap();
    assert_eq!(ready["result"]["registered"], true);
    Some((fixture, store, publication, ready["result"].clone()))
}
