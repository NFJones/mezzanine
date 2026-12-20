//! Conservative topology selection for local Copilot telemetry routing.
//!
//! A match selects a candidate path only. It cannot prove executable origin,
//! ancestry, a connected writer, or control/accounting authority. Raw argv is
//! never retained or emitted.

use mez_mux::process::ProcessParentIdentity;

/// Positive classification requires the observed process incarnation, local
/// ownership, and the native executable, not just a matching argument prefix.
/// The caller still owns the writer's ancestry check and admission.
pub(crate) fn verify_managed_server(daemon: &ProcessParentIdentity) -> Option<bool> {
    use mez_mux::process::{process_executable_identity_for_pid, process_parent_identity_for_pid};

    let pid = daemon.process_id;
    let managed = observed_managed_server(pid)?;
    if managed {
        let executable = process_executable_identity_for_pid(pid).ok()?;
        if !same_user_process(pid)
            || executable.start_token != daemon.start_token
            || executable.executable_path.file_name() != Some(std::ffi::OsStr::new("copilot"))
        {
            return None;
        }
    }
    (process_parent_identity_for_pid(pid).as_ref() == Some(daemon)).then_some(managed)
}

/// Linux process ownership check for the managed routing path. Other hosts
/// cannot positively classify this topology.
pub(crate) fn same_user_process(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;

        std::fs::metadata(format!("/proc/{pid}"))
            .is_ok_and(|metadata| metadata.uid() == crate::runtime::current_effective_uid())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Recognizes the fixed prefix used by the observed managed-server launch.
/// Do not search arbitrary option values or accept a generic server invocation.
#[cfg(any(target_os = "linux", test))]
fn is_managed_server(arguments: &[Vec<u8>]) -> bool {
    let [program, server, port, zero, managed, ..] = arguments else {
        return false;
    };
    program.rsplit(|byte| *byte == b'/').next() == Some(b"copilot")
        && server == b"--server"
        && port == b"--port"
        && zero == b"0"
        && managed == b"--managed-server"
}

/// Returns an inert hint tied to a bounded native argument observation. On
/// Linux, missing evidence is distinct from an inspected non-managed launch.
/// Hosts without a positive reader support only the existing direct path.
fn observed_managed_server(pid: u32) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        mez_mux::process::classify_linux_process_arguments(pid, is_managed_server)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_topology_distinguishes_managed_launch_from_user_arguments() {
        for (argv, expected) in [
            (
                &[
                    "/fixture/bin/copilot",
                    "--server",
                    "--port",
                    "0",
                    "--managed-server",
                    "--model",
                    "fixture",
                ][..],
                true,
            ),
            (&["copilot", "--server", "--port", "0"][..], false),
            (
                &[
                    "copilot",
                    "--prompt",
                    "--server",
                    "--port",
                    "0",
                    "--managed-server",
                ][..],
                false,
            ),
            (
                &["copilot", "--server", "--port", "1234", "--managed-server"][..],
                false,
            ),
            (
                &["other", "--server", "--port", "0", "--managed-server"][..],
                false,
            ),
        ] {
            let arguments = argv
                .iter()
                .map(|arg| arg.as_bytes().to_vec())
                .collect::<Vec<_>>();
            assert_eq!(is_managed_server(&arguments), expected, "{argv:?}");
        }
    }
}
