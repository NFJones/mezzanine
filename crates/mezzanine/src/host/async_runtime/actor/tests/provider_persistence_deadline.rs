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
        actor
            .timers
            .provider_persistence
            .get("original")
            .map(|clock| (&clock.key, clock.deadline)),
        Some((&second, deadline))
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
        actor
            .timers
            .provider_persistence
            .get("original")
            .map(|clock| (&clock.key, clock.deadline)),
        Some((&first, later))
    );
    actor.track_runtime_timer_side_effect(&RuntimeSideEffect::CancelTimer { key: first });
    assert!(actor.timers.provider_persistence.is_empty());
}

/// Controlled monotonic instants prove long/repeated holds exclude time once,
/// while query/executor intervals and already exhausted allowances stay finite.
#[test]
fn persistence_deadline_numeric_wait_preserves_only_remaining_active_time() {
    use super::super::provider_persistence_deadline::PersistenceDeadline;
    use std::time::Duration;
    let start = tokio::time::Instant::now();
    let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, "clock", 1);
    let mut clock = PersistenceDeadline::new(key.clone(), start + Duration::from_secs(10));
    clock.reconcile(true, start + Duration::from_secs(3));
    clock.reconcile(true, start + Duration::from_secs(100));
    assert!(!clock.expired(start + Duration::from_secs(100)));
    clock.reconcile(false, start + Duration::from_secs(103));
    assert_eq!(clock.deadline, start + Duration::from_secs(110));
    // Repeated active observations cannot renew the seven seconds remaining.
    clock.reconcile(false, start + Duration::from_secs(104));
    assert!(!clock.expired(start + Duration::from_secs(109)));
    assert!(clock.expired(start + Duration::from_secs(110)));
    clock.reconcile(true, start + Duration::from_secs(111));
    clock.reconcile(false, start + Duration::from_secs(200));
    assert_eq!(clock.deadline, start + Duration::from_secs(110));
    assert!(clock.expired(start + Duration::from_secs(200)));
    assert_eq!(clock.key, key);
}
