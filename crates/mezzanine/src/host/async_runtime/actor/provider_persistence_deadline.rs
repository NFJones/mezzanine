//! The existing response-persistence clock, excluding proven budget and capacity waits.
//! Query/executor custody stays active; callbacks never create a new allowance.

use super::{AsyncRuntimeSessionActor, RuntimeTimerKey};
use tokio::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::async_runtime) struct PersistenceDeadline {
    pub(in crate::host::async_runtime) key: RuntimeTimerKey,
    pub(in crate::host::async_runtime) deadline: Instant,
    held_at: Option<Instant>,
}

impl PersistenceDeadline {
    pub(super) fn new(key: RuntimeTimerKey, deadline: Instant) -> Self {
        Self {
            key,
            deadline,
            held_at: None,
        }
    }

    /// Preserve remaining active time; a hold observed after exhaustion cannot
    /// revive the allowance. Repeated held observations keep the first clock.
    pub(super) fn reconcile(&mut self, held: bool, now: Instant) {
        if held {
            if self.held_at.is_none() && now < self.deadline {
                self.held_at = Some(now);
            }
        } else if let Some(started) = self.held_at.take() {
            // An unrepresentable extension fails closed at the original finite
            // deadline, rather than panicking or inventing a renewed allowance.
            if let Some(deadline) = self
                .deadline
                .checked_add(now.saturating_duration_since(started))
            {
                self.deadline = deadline;
            }
        }
    }

    pub(super) fn held(&self) -> bool {
        self.held_at.is_some()
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        !self.held() && now >= self.deadline
    }
}

impl AsyncRuntimeSessionActor {
    /// Called after prepare/finish and before timer adoption. No I/O, new timer
    /// owner or query is created. Existing callback ownership stays outstanding.
    pub(super) fn reconcile_persistence_budget_clock(&mut self, turn: &str) {
        let held = self.service.budget_persistence_deadline_is_held(turn);
        if let Some(clock) = self.timers.provider_persistence.get_mut(turn) {
            clock.reconcile(held, Instant::now());
        }
    }
}
