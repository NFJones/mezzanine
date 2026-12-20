//! Pane process and pseudoterminal management.
//!
//! Pane processes run behind pseudoterminals so interactive programs see normal
//! terminal semantics. This module owns the crate-backed PTY calls needed to
//! spawn the resolved shell, optionally replace it with an explicit command
//! through shell `exec`, set the pane environment, and propagate resize events.

/// Exposes the manager module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod manager;
/// Exposes the pane module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod pane;
/// Exposes bounded native parent/incarnation observations and ancestry evidence.
mod process_ancestry;
/// Bounded sensitive argv observations for local topology diagnostics only.
mod process_arguments;
/// Exposes native pane-process metadata lookup behind one portable boundary.
mod process_metadata;
/// Exposes the pty module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod pty;
/// Exact-child return slots shared with the session cleanup owner.
mod retirement;
/// Exposes the signals module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod signals;
/// Exposes the spawn module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod spawn;
/// Exposes the types module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod types;

pub use manager::PaneProcessManager;
pub use pane::PaneProcess;
#[doc(hidden)]
pub use pane::{
    PTY_INPUT_WRITE_CHUNK_BYTES, SHELL_INPUT_RECORD_ACK_BYTE, loader_input_record_requires_ack,
    receiver_input_record_requires_ack, shell_input_record_requires_ack,
    shell_input_record_starts_fish_receiver, write_pty_fd_nonblocking_io,
};
#[doc(hidden)]
pub use process_ancestry::{
    ProcessAncestry, ProcessAncestryUnavailable, ProcessParentIdentity, process_ancestry,
    process_parent_identity_for_pid,
};
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub use process_arguments::classify_linux_process_arguments;
pub use process_arguments::process_argument_refusal_for_pid;
#[doc(hidden)]
pub use process_metadata::filesystem_credentials_for_pid;
#[doc(hidden)]
pub use process_metadata::{
    ProcessCredentials, ProcessInstanceIdentity, ProcessInstanceIdentityUnavailable,
    RawEnvironmentEntry, current_working_directory_for_pid, process_credentials_for_pid,
    process_environment_for_pid, process_executable_identity_for_pid,
    process_executable_path_for_pid, process_start_token_for_pid,
};
pub use retirement::{
    PaneProcessChildReservation, PaneProcessCleanupAttempt, PaneProcessCleanupIdentity,
    PaneProcessRetirementOwner, PreparedPaneProcessCleanupRetry, RetainedPaneChild,
};
pub use spawn::{
    pane_command_plan, shell_command_from_argv, spawn_argv_pty_process, spawn_pane_process,
    spawn_pane_process_with_start_directory, spawn_retained_argv_pty_process,
};
pub use types::{
    ExitedPaneProcess, PaneCommandPlan, PaneExitStatus, PaneProcessEnvironment, PaneProcessLaunch,
    PaneProcessOutput, ShellInputDelivery, ShellInputPacing, ShellInputRecordError,
};

/// Exposes the tests module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod tests;
