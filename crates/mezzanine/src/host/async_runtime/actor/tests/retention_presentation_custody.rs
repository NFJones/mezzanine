//! Automatic retention must not delete a destination with newly accepted output.

use super::super::{AsyncRuntimeActorConfig, AsyncRuntimeSessionActor, RuntimeSideEffect};
use crate::storage::transcript::{AgentTranscriptStore, SavedSessionRetentionPolicy};
use crate::test_support::runtime::RuntimeServiceFixture;

#[tokio::test(flavor = "current_thread")]
async fn issued_retention_preserves_later_presentation_custody() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-issued-retention-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let mut store = AgentTranscriptStore::new(root.clone());
    store
        .set_saved_session_retention_policy(SavedSessionRetentionPolicy {
            max_active_sessions: 10,
            retention_days: 1,
        })
        .unwrap();
    for conversation in ["late-owner", "unrelated-expired"] {
        store
            .append(&TranscriptEntry {
                conversation_id: conversation.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "saved-turn".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "saved history".into(),
            })
            .unwrap();
    }
    let mut service = RuntimeServiceFixture::new().build();
    service.set_agent_transcript_store(store.clone());
    let (_handle, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let mut issued = actor
        .drain_persistence_attempts(1, false, Default::default())
        .unwrap();
    let Some((
        RuntimeSideEffect::PersistSavedSessionRetention {
            store: worker_store,
            now_unix_seconds,
            protected_conversation_ids,
            ..
        },
        None,
    )) = issued.pop()
    else {
        panic!("expected the original retention offer");
    };
    assert!(!protected_conversation_ids.contains("late-owner"));

    actor
        .service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    actor
        .service
        .agent_shell_store_mut()
        .bind_conversation("%1", "late-owner", 1)
        .unwrap();
    actor
        .service
        .append_agent_assistant_text_to_terminal_buffer("%1", "LATEOUTPUT")
        .unwrap();
    let transition = actor.service.drain_transcript_persistence_transition();
    let [
        RuntimeSideEffect::PersistPresentationEntries {
            attempt,
            entries,
            path,
            ..
        },
    ] = transition.side_effects.as_slice()
    else {
        panic!("expected one pending presentation append");
    };
    assert!(
        actor
            .service
            .retains_in_flight_static_presentation_for_tests(*attempt, &entries[0], path)
    );

    let report = worker_store
        .enforce_saved_session_retention(now_unix_seconds, &protected_conversation_ids)
        .unwrap();
    let late_survived = store.saved_session("late-owner").unwrap().is_some();
    drop(actor);
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        late_survived,
        "retention deleted the destination after output admission"
    );
    assert_eq!(report.deleted_conversation_ids, ["unrelated-expired"]);
    assert!(report.failures.is_empty());
}
