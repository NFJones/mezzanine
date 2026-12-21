//! Conservative topology selection for local Copilot telemetry routing.
//!
//! A match selects a candidate path only. It cannot prove executable origin,
//! ancestry, a connected writer, or control/accounting authority. Raw argv is
//! never retained or emitted.

use super::harness_pairing::{self, LaunchEnvelope, PairingRoute};
use crate::config::ConfigPaths;
use crate::error::{MezError, Result};
use crate::runtime::{RuntimeEnv, current_effective_uid, default_socket_directory};
use mez_mux::process::{ProcessParentIdentity, process_environment_for_pid};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(crate) mod classic_writer;
#[cfg(target_os = "linux")]
pub(crate) mod extension_writer;

/// Fences a native-qualified daemon's route against concurrent publication.
/// The root and destination come from the receiving service, not the callback.
/// Keep the returned lock through the source transaction, but never through a
/// socket exchange. This guard does not establish writer or source authority.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn lock_current_destination(
    root: &Path,
    daemon: &ProcessParentIdentity,
    route: &PairingRoute,
    server: &str,
    socket: &Path,
    generation: u64,
) -> Result<std::fs::File> {
    let changed = || MezError::conflict("Copilot daemon route changed");
    if generation == 0
        || !socket.is_absolute()
        || !route
            .root
            .to_str()
            .is_some_and(|path| harness_pairing::same_root(path, root))
    {
        return Err(changed());
    }
    let uid = current_effective_uid();
    let lock = harness_pairing::try_route_lock(root, uid, daemon)
        .map_err(|_| changed())?
        .ok_or_else(|| MezError::rate_limited("Copilot route transaction busy"))?;
    let path = harness_pairing::state_file_path(root, uid, daemon.process_id, daemon.start_token);
    let state = harness_pairing::read_state(&path)
        .map_err(|_| changed())?
        .ok_or_else(changed)?;
    if !harness_pairing::state_matches_route(&state, route, daemon)
        || state.current_server.as_deref() != Some(server)
        || state.current_socket.as_deref().map(Path::new) != Some(socket)
        || state.generation != generation
    {
        return Err(changed());
    }
    Ok(lock)
}

/// Resolve observed launch evidence, optionally constrained to the receiving
/// server's config root. This is route verification, not writer admission.
pub(crate) fn launch_route(
    daemon: &ProcessParentIdentity,
    observed: Option<&LaunchEnvelope>,
    expected_root: Option<&Path>,
) -> Result<PairingRoute> {
    let matches_root = |root: &Path| {
        expected_root.is_none_or(|expected| {
            root.to_str()
                .is_some_and(|root| harness_pairing::same_root(root, expected))
        })
    };
    if let Some(envelope) = observed {
        let mut route = PairingRoute::from_envelope(envelope);
        route.require_native_server = true;
        if !matches_root(&route.root) {
            return Err(MezError::forbidden("Copilot launch root mismatch"));
        }
        let receipt =
            harness_pairing::read_receipt(expected_root.unwrap_or(&route.root), &envelope.token)?;
        let issuer = harness_pairing::server_instance_id(
            receipt.original_server_pid,
            receipt.original_server_start_token,
            &receipt.session,
            receipt.created_at_unix_seconds,
        );
        if receipt.uid != current_effective_uid()
            || receipt.original_server_start_token == 0
            || receipt.original_server != issuer
            || receipt.original_server != envelope.original_server
            || receipt.original_socket != envelope.original_socket
            || receipt.session != envelope.session
            || receipt.window != envelope.window
            || receipt.pane != envelope.pane
        {
            return Err(MezError::forbidden("Copilot launch receipt mismatch"));
        }
        return Ok(route);
    }
    let route = no_original_route(daemon)?;
    if !matches_root(&route.root) {
        return Err(MezError::forbidden("Copilot launch root mismatch"));
    }
    Ok(route)
}

/// A preexisting daemon selects its roots from its own startup environment,
/// not the helper's or the receiving server's environment.
fn no_original_route(daemon: &ProcessParentIdentity) -> Result<PairingRoute> {
    let unavailable = || MezError::forbidden("Copilot daemon startup paths unavailable");
    let environment = process_environment_for_pid(daemon.process_id).ok_or_else(unavailable)?;
    let read_path = |key: &[u8]| -> Result<Option<OsString>> {
        let mut matches = environment.iter().filter(|entry| entry.key == key);
        let first = matches.next();
        if matches.next().is_some() {
            return Err(unavailable());
        }
        Ok(first.map(|entry| OsString::from_vec(entry.value.to_vec())))
    };
    // A launch that still advertises a Mez pane is not evidence of a daemon
    // started outside Mez. Missing proof must not turn into a new pairing.
    for marker in [
        harness_pairing::ENV_VAR.as_bytes(),
        b"MEZ",
        b"MEZ_SESSION",
        b"MEZ_WINDOW",
        b"MEZ_PANE",
    ] {
        if read_path(marker)?.is_some() {
            return Err(MezError::forbidden(
                "Copilot launch association unavailable",
            ));
        }
    }
    let home = PathBuf::from(read_path(b"HOME")?.ok_or_else(unavailable)?);
    if !home.is_absolute() {
        return Err(unavailable());
    }
    let paths = ConfigPaths::from_home(home);
    let runtime = default_socket_directory(&RuntimeEnv {
        mez_tmpdir: read_path(b"MEZ_TMPDIR")?,
        xdg_runtime_dir: read_path(b"XDG_RUNTIME_DIR")?,
        tmpdir: read_path(b"TMPDIR")?,
        uid: current_effective_uid(),
    })?;
    Ok(PairingRoute::copilot_no_original(
        paths.root().to_path_buf(),
        runtime.path,
        daemon,
    ))
}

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

/// A managed extension host must be a direct child running the daemon's own
/// executable in the observed two-argument bootstrap mode. This qualifies a
/// process shape, not an extension module, session, or connected Unix writer.
#[cfg(target_os = "linux")]
pub(crate) fn verify_managed_extension_host(
    writer: &ProcessParentIdentity,
    daemon: &ProcessParentIdentity,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        use mez_mux::process::{classify_linux_process_arguments, process_parent_identity_for_pid};
        use std::os::unix::fs::MetadataExt;

        let same_executable = || {
            let key = |pid| {
                let metadata = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
                metadata
                    .is_file()
                    .then_some((metadata.dev(), metadata.ino()))
            };
            key(writer.process_id).is_some_and(|identity| key(daemon.process_id) == Some(identity))
        };
        writer.parent_process_id == daemon.process_id
            && same_user_process(writer.process_id)
            && verify_managed_server(daemon) == Some(true)
            && same_executable()
            && classify_linux_process_arguments(writer.process_id, is_extension_bootstrap)
                == Some(true)
            && process_parent_identity_for_pid(writer.process_id).as_ref() == Some(writer)
            && process_parent_identity_for_pid(daemon.process_id).as_ref() == Some(daemon)
            && same_executable()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (writer, daemon);
        false
    }
}

#[cfg(any(target_os = "linux", test))]
fn is_extension_bootstrap(arguments: &[Vec<u8>]) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let [program, bootstrap] = arguments else {
        return false;
    };
    let bootstrap = Path::new(std::ffi::OsStr::from_bytes(bootstrap));
    program.rsplit(|byte| *byte == b'/').next() == Some(b"copilot")
        && bootstrap.is_absolute()
        && bootstrap.ends_with("preloads/extension_bootstrap.mjs")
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
    fn copilot_launch_route_requires_matching_root_and_receipt() {
        use std::os::unix::fs::DirBuilderExt;

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let path =
            std::env::temp_dir().join(format!("mez-copilot-root-{:032x}", rand::random::<u128>()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let fixture = Fixture(path);
        let root = fixture.0.as_path();
        let socket = root.join("control.sock");
        let server_pid = std::process::id();
        let start = 123;
        let server = harness_pairing::server_instance_id(server_pid, start, "fixture", 1);
        let raw = harness_pairing::create_launch_envelope(
            root, root, &socket, "fixture", "@1", "%1", &server, server_pid, start, 1,
        )
        .unwrap();
        let envelope = harness_pairing::parse_envelope(&raw).unwrap();
        let daemon = ProcessParentIdentity {
            process_id: server_pid,
            parent_process_id: 0,
            start_token: start,
        };
        let route = launch_route(&daemon, Some(&envelope), Some(root)).unwrap();
        assert_eq!(route.original_server.as_deref(), Some(server.as_str()));
        assert!(!route.is_no_original());
        assert!(launch_route(&daemon, Some(&envelope), Some(&root.join("other"))).is_err());
        let uid = current_effective_uid();
        let state_path = harness_pairing::state_file_path(root, uid, server_pid, start);
        assert!(lock_current_destination(root, &daemon, &route, &server, &socket, 1).is_err());
        let mut state = harness_pairing::PairingState {
            protocol: envelope.protocol.clone(),
            original_server: server.clone(),
            original_socket: envelope.original_socket.clone(),
            current_server: Some(server.clone()),
            current_socket: Some(envelope.original_socket.clone()),
            generation: 1,
            token: envelope.token.clone(),
            daemon_pid: server_pid,
            daemon_start_token: start,
            no_original: false,
        };
        harness_pairing::write_state(&state_path, &state).unwrap();
        let lock = lock_current_destination(root, &daemon, &route, &server, &socket, 1).unwrap();
        assert!(
            harness_pairing::try_route_lock(root, uid, &daemon)
                .unwrap()
                .is_none()
        );
        drop(lock);
        assert!(lock_current_destination(root, &daemon, &route, &server, &socket, 2).is_err());
        assert!(
            lock_current_destination(root, &daemon, &route, "other-server", &socket, 1).is_err()
        );
        assert!(
            lock_current_destination(root, &daemon, &route, &server, &root.join("other.sock"), 1)
                .is_err()
        );
        let successor = root.join("successor.sock");
        state.current_server = Some("successor".into());
        state.current_socket = Some(successor.to_str().unwrap().into());
        state.generation = 2;
        let publication = harness_pairing::try_route_lock(root, uid, &daemon)
            .unwrap()
            .unwrap();
        harness_pairing::write_state(&state_path, &state).unwrap();
        drop(publication);
        assert!(lock_current_destination(root, &daemon, &route, &server, &socket, 1).is_err());
        assert!(
            lock_current_destination(root, &daemon, &route, "successor", &successor, 2).is_ok()
        );
        let mut mismatched = envelope;
        mismatched.pane = "%2".into();
        assert!(launch_route(&daemon, Some(&mismatched), Some(root)).is_err());
        let raw = harness_pairing::create_launch_envelope(
            root,
            root,
            &socket,
            "fixture",
            "@1",
            "%1",
            &server,
            server_pid,
            start + 1,
            1,
        )
        .unwrap();
        let mismatched = harness_pairing::parse_envelope(&raw).unwrap();
        assert!(launch_route(&daemon, Some(&mismatched), Some(root)).is_err());
    }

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
