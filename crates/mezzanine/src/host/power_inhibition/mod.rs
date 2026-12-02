//! Product lifecycle and generation tracking for native power assertions.

mod service;

pub(crate) use mez_host_platform::power_inhibition::{
    PowerInhibitionBackend, PowerInhibitionBackendKind, PowerInhibitionController,
    PowerInhibitionErrorClass, PowerInhibitionMode, PowerInhibitionResourceState,
    PowerInhibitionState,
};
#[cfg(test)]
pub(crate) use mez_host_platform::power_inhibition::{
    PowerInhibitionLease, PowerInhibitionResource,
};
#[cfg(test)]
pub(crate) use service::power_inhibition_service;
pub(crate) use service::{PowerInhibitionHandle, PowerInhibitionSnapshot, PowerInhibitionWorker};

/// Creates the production latest-value handle and blocking worker for one session.
pub(crate) fn production_power_inhibition_service() -> (
    PowerInhibitionHandle,
    PowerInhibitionWorker<Box<dyn PowerInhibitionBackend>>,
) {
    service::power_inhibition_service(
        mez_host_platform::power_inhibition::production_power_inhibition_controller(),
    )
}
