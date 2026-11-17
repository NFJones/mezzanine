//! Exact persistence timer ownership retires the deadline with its key.

use super::super::*;

#[tokio::test(flavor = "current_thread")]
async fn persistence_deadline_terminal_and_stale_cancellations_are_exact() {
    let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let (_handle, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let first = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, "original", 1);
    let second = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, "original", 2);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    actor.track_runtime_timer_side_effect(&RuntimeSideEffect::ScheduleTimerAt {
        key: first.clone(),
        deadline,
    });
    actor.track_runtime_timer_side_effect(&RuntimeSideEffect::ScheduleTimerAt {
        key: second.clone(),
        deadline,
    });
    actor.track_runtime_timer_side_effect(&RuntimeSideEffect::CancelTimer { key: first.clone() });
    assert_eq!(
        actor.timers.provider_persistence.get("original"),
        Some(&(second.clone(), deadline))
    );
    assert!(
        actor
            .provider_persistence_cancel_timer_side_effects("original", 1)
            .is_empty()
    );
    assert_eq!(
        actor
            .provider_persistence_cancel_timer_side_effects("original", 2)
            .len(),
        1
    );
    assert!(actor.timers.provider_persistence.is_empty());

    // Once terminal metadata is removed, a later schedule can establish a
    // different deadline. This is a tracker control, not a full later episode.
    let later = deadline + std::time::Duration::from_secs(30);
    actor.track_runtime_timer_side_effect(&RuntimeSideEffect::ScheduleTimerAt {
        key: first.clone(),
        deadline: later,
    });
    assert_eq!(
        actor.timers.provider_persistence.get("original"),
        Some(&(first.clone(), later))
    );
    actor.track_runtime_timer_side_effect(&RuntimeSideEffect::CancelTimer { key: first });
    assert!(actor.timers.provider_persistence.is_empty());
}
