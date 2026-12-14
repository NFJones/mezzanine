//! Async runtime actor fixture owned by the async-runtime tests.
//!
//! Async runtime tests repeatedly build the same default session actor from a
//! runtime service and default actor configuration. This module keeps that
//! setup beside its sole owning test tree.

use crate::host::async_runtime::{
    AsyncRuntimeActorConfig, AsyncRuntimeSessionActor, AsyncRuntimeSessionHandle,
};
use crate::runtime::RuntimeSessionService;

/// Runs the initial retention offer before a fixture takes over the writer lane.
pub(in crate::host::async_runtime) async fn settle_startup_retention(
    handle: &AsyncRuntimeSessionHandle,
) {
    use crate::host::async_runtime::{
        AsyncRuntimeSideEffectServiceConfig, run_async_persistence_side_effect_service,
    };
    let report = run_async_persistence_side_effect_service(
        handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            ..Default::default()
        },
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!((report.drained, report.completed, report.failed), (1, 1, 0));
}

/// Drives a checkpoint or presentation write that blocks a manual drain.
pub(super) async fn settle_head_metadata(handle: &AsyncRuntimeSessionHandle) -> bool {
    use crate::host::async_runtime::{
        AsyncRuntimeSideEffectServiceConfig, run_async_persistence_side_effect_service,
    };
    if !matches!(
        handle
            .inspect_queued_persistence_for_tests(1)
            .await
            .unwrap()
            .as_slice(),
        [
            crate::runtime::RuntimeSideEffect::PersistAgentSessionMetadata { .. }
                | crate::runtime::RuntimeSideEffect::PersistPresentationEntries { .. }
                | crate::runtime::RuntimeSideEffect::PersistSteeringPresentation { .. }
        ]
    ) {
        return false;
    }
    let report = run_async_persistence_side_effect_service(
        handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            drain_limit: 1,
            ..Default::default()
        },
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0);
    report.completed == 1
}

/// Preserves the compatibility drain's prefix while settling intervening history writes.
pub(in crate::host::async_runtime) async fn drain_after_metadata(
    handle: &AsyncRuntimeSessionHandle,
) -> Vec<crate::runtime::RuntimeSideEffect> {
    const LIMIT: usize = 64;
    let mut effects = Vec::new();
    for _ in 0..LIMIT {
        effects.extend(handle.drain_persistence_side_effects(LIMIT).await.unwrap());
        if !settle_head_metadata(handle).await {
            break;
        }
    }
    effects
}

/// Builds an async runtime session actor with stable test defaults.
#[derive(Debug)]
pub(super) struct AsyncRuntimeActorFixture {
    service: RuntimeSessionService,
    config: AsyncRuntimeActorConfig,
}

impl AsyncRuntimeActorFixture {
    /// Creates a fixture from a caller-supplied runtime service.
    pub(super) fn from_service(service: RuntimeSessionService) -> Self {
        Self {
            service,
            config: AsyncRuntimeActorConfig::default(),
        }
    }

    /// Replaces the actor configuration for tests exercising bounded queues.
    pub(super) fn config(mut self, config: AsyncRuntimeActorConfig) -> Self {
        self.config = config;
        self
    }

    /// Builds the async runtime actor and handle.
    pub(super) fn build(
        self,
    ) -> crate::Result<(AsyncRuntimeSessionHandle, AsyncRuntimeSessionActor)> {
        AsyncRuntimeSessionActor::new(self.service, self.config)
    }
}
