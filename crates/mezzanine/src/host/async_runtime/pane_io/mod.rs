//! Async pane process I/O driver boundary.
//!
//! Tokio-native pane process I/O workers.
//!
//! The runtime actor owns pane state, while one Tokio task owns each live pane
//! process and PTY master. The backend reads and writes the PTY through
//! nonblocking file descriptors, converts output and side-effect completions
//! into typed runtime events, and keeps I/O failure handling local to the pane
//! instead of letting one pane block the whole runtime.

use super::{
    AsyncRuntimeService, AsyncRuntimeServiceExit, AsyncRuntimeSessionHandle, Duration, MezError,
    PaneEvent, PaneForegroundProcessObservation, PaneProcessEvent, PaneProcessInstance,
    PaneProcessIoEffect, ProcessEvent, Result, RuntimeEvent, RuntimeEventBatch,
    RuntimeEventIngressReport, RuntimeLifecycleState, RuntimeSideEffect, Size,
    is_terminal_runtime_lifecycle_state,
};
use std::collections::{HashSet, VecDeque};
use std::os::fd::{AsRawFd, OwnedFd};
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

/// Maximum time to wait for one PTY input chunk to become writable.
///
/// Agent shell transactions must never be able to wedge the async pane worker
/// while delivering generated input. A stalled PTY write is surfaced as a pane
/// write failure so runtime transaction timeouts and diagnostics can proceed.
const PANE_INPUT_WRITE_READY_TIMEOUT: Duration = Duration::from_secs(10);

mod delivery;
mod driver;
#[cfg(test)]
mod driver_service;
#[cfg(test)]
mod fake;
mod helpers;
pub(in crate::host::async_runtime) use helpers::JoinedNativePaneRetirement;
pub(super) use helpers::{
    submit_pane_runtime_events_bounded, submit_persistence_bookkeeping_result_bounded,
};
mod process_service;
mod pty;
mod retirement;
mod service_types;
#[cfg(test)]
mod side_effects;
mod supervisor;

pub(super) use super::{PaneExitStatus, PaneProcess};
pub use driver::{
    AsyncPaneForegroundProcess, AsyncPaneIoFuture, AsyncPaneProcessDriver,
    AsyncPaneProcessDriverConfig, AsyncPaneProcessIo,
};
#[cfg(test)]
pub use driver_service::{
    AsyncPaneProcessDriverServiceConfig, run_async_pane_process_driver_service,
};
#[cfg(test)]
pub use fake::AsyncFakePaneProcessIo;
#[cfg(test)]
pub(in crate::host::async_runtime) use helpers::join_transferred_pane_for_tests;
#[cfg(test)]
pub(crate) use helpers::run_owned_pane_process_worker;
#[cfg(test)]
pub use process_service::run_async_pane_process_service;
pub use pty::AsyncPtyPaneProcessIo;
#[cfg(test)]
pub(crate) use retirement::drain_native_pane_retirement;
pub(crate) use retirement::{
    NATIVE_PANE_RETIREMENT_TIMEOUT, advance_native_pane_retirement_for_attempt,
    drain_native_pane_retirement_for_attempt,
};
pub(crate) use service_types::AsyncPaneProcessWorkerOutcome;
#[cfg(test)]
pub use service_types::{AsyncPaneIoSideEffectServiceConfig, AsyncPaneIoSideEffectServiceReport};
pub use service_types::{
    AsyncPaneProcessServiceConfig, AsyncPaneProcessServiceReport,
    AsyncPaneProcessSupervisorServiceConfig, AsyncPaneProcessSupervisorServiceReport,
};
#[cfg(test)]
pub use side_effects::run_async_pane_io_side_effect_service;
pub use supervisor::build_async_pane_process_supervisor_service;
#[cfg(test)]
pub use supervisor::run_async_pane_process_supervisor_service;

#[cfg(test)]
pub(crate) use supervisor::{
    run_fixture_pane_process_supervisor, wait_for_fixture_supervisor_event_or_stop,
};

#[cfg(test)]
mod tests;
