//! Fixed route selection for the Copilot extension. No telemetry is sent here;
//! the extension remains the writer and the receiving server owns admission.

use super::{MezError, Result, Write};
use crate::config::ConfigPaths;
use crate::integrations::copilot_topology;
use crate::integrations::harness_pairing::{self, PairedSelection, PairingRoute};
use crate::runtime::{RuntimeEnv, current_effective_uid, default_socket_directory};
use mez_mux::process::{
    ProcessParentIdentity, process_environment_for_pid, process_executable_identity_for_pid,
    process_parent_identity_for_pid,
};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::Duration;

/// Positive topology selection currently uses Linux procfs. Inaccessible or
/// non-user-owned process records are not eligible for the pairing path.
#[cfg(target_os = "linux")]
fn same_user_process(pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;

    std::fs::metadata(format!("/proc/{pid}"))
        .is_ok_and(|metadata| metadata.uid() == current_effective_uid())
}

#[cfg(not(target_os = "linux"))]
fn same_user_process(_pid: u32) -> bool {
    false
}

/// This helper is spawned directly by the extension, which is itself a daemon
/// child. PIDs are derived from the live tree, never supplied by the caller.
#[derive(PartialEq, Eq)]
struct ExtensionAncestry {
    helper: ProcessParentIdentity,
    writer: ProcessParentIdentity,
    daemon: ProcessParentIdentity,
}

fn observe_extension() -> Result<Option<ExtensionAncestry>> {
    let unavailable = || MezError::forbidden("Copilot route ancestry unavailable");
    let helper = process_parent_identity_for_pid(std::process::id()).ok_or_else(unavailable)?;
    let writer =
        process_parent_identity_for_pid(helper.parent_process_id).ok_or_else(unavailable)?;
    let daemon =
        process_parent_identity_for_pid(writer.parent_process_id).ok_or_else(unavailable)?;
    let managed =
        copilot_topology::observed_managed_server(daemon.process_id).ok_or_else(unavailable)?;
    if process_parent_identity_for_pid(daemon.process_id) != Some(daemon)
        || process_parent_identity_for_pid(writer.process_id) != Some(writer)
        || process_parent_identity_for_pid(helper.process_id) != Some(helper)
    {
        return Err(unavailable());
    }
    if !managed {
        return Ok(None);
    }
    let executable =
        process_executable_identity_for_pid(daemon.process_id).map_err(|_| unavailable())?;
    if !same_user_process(writer.process_id)
        || !same_user_process(daemon.process_id)
        || executable.start_token != daemon.start_token
        || executable.executable_path.file_name() != Some(std::ffi::OsStr::new("copilot"))
    {
        return Err(unavailable());
    }
    Ok(Some(ExtensionAncestry {
        helper,
        writer,
        daemon,
    }))
}

fn route_context(daemon: &ProcessParentIdentity) -> Result<PairingRoute> {
    let inherited = std::env::var_os(harness_pairing::ENV_VAR)
        .map(|association| {
            let text = association
                .to_str()
                .ok_or_else(|| MezError::forbidden("launch association unavailable"))?;
            harness_pairing::parse_envelope(text)
        })
        .transpose()?;
    let observed = harness_pairing::observed_launch_envelope(daemon.process_id)
        .map_err(|_| MezError::forbidden("Copilot launch association unavailable"))?;
    if inherited != observed {
        return Err(MezError::forbidden("Copilot launch association mismatch"));
    }
    if let Some(envelope) = observed {
        let route = PairingRoute::from_envelope(&envelope);
        let receipt = harness_pairing::read_receipt(&route.root, &envelope.token)?;
        if receipt.uid != current_effective_uid()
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
    no_original_route(daemon)
}

/// A preexisting daemon selects its own roots. The extension and resolver may
/// run with a different environment and cannot choose the daemon's namespace.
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
    // Recheck absence in the same observation as the path selectors.
    if read_path(harness_pairing::ENV_VAR.as_bytes())?.is_some() {
        return Err(unavailable());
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

/// Only the fixed helper dispositions and routing data cross stdout. The
/// paired variant declares fields in the order used by the strict JS decoder.
#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
enum ExtensionRouteReply {
    NotManaged,
    Waiting,
    #[serde(untagged)]
    Paired(PairedExtensionRoute),
}

#[derive(serde::Serialize)]
struct PairedExtensionRoute {
    generation: u64,
    socket: String,
    status: &'static str,
}

/// Stdout has one bounded JSON reply on success and nothing on refusal. Never
/// disclose launch receipts, daemon arguments, or any configuration paths.
pub(super) fn print_extension_route() -> Result<()> {
    let reply = if let Some(ancestry) = observe_extension()? {
        let route = route_context(&ancestry.daemon)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(select_extension_route(&route, &ancestry))?
    } else {
        ExtensionRouteReply::NotManaged
    };
    let reply = serde_json::to_string(&reply)
        .map_err(|_| MezError::invalid_state("Copilot route reply unavailable"))?;
    writeln!(std::io::stdout(), "{reply}")?;
    Ok(())
}

async fn select_extension_route(
    route: &PairingRoute,
    ancestry: &ExtensionAncestry,
) -> Result<ExtensionRouteReply> {
    let daemon = &ancestry.daemon;
    let uid = current_effective_uid();
    let Some(_delivery) = harness_pairing::try_delivery_lock(&route.root, uid, daemon)? else {
        return Ok(ExtensionRouteReply::Waiting);
    };
    let state_path =
        harness_pairing::state_file_path(&route.root, uid, daemon.process_id, daemon.start_token);
    let previous = harness_pairing::read_state(&state_path)?;
    let Ok(selection) = tokio::time::timeout(
        Duration::from_secs(3),
        harness_pairing::resolve_pairing_route(route, daemon, previous.as_ref()),
    )
    .await
    else {
        // An incomplete probe is not evidence that the current server died.
        return Ok(ExtensionRouteReply::Waiting);
    };
    let Some(_publication) = harness_pairing::try_route_lock(&route.root, uid, daemon)? else {
        return Ok(ExtensionRouteReply::Waiting);
    };
    if observe_extension()?.as_ref() != Some(ancestry) {
        return Err(MezError::forbidden(
            "Copilot ancestry changed during pairing",
        ));
    }
    match selection {
        PairedSelection::Target { socket, reply } => {
            let state = harness_pairing::persist_pairing_selection(
                route,
                daemon,
                &state_path,
                previous,
                &reply,
                &socket,
            )?;
            let socket = state
                .current_socket
                .ok_or_else(|| MezError::invalid_state("published Copilot route has no socket"))?;
            Ok(ExtensionRouteReply::Paired(PairedExtensionRoute {
                generation: state.generation,
                socket,
                status: "paired",
            }))
        }
        PairedSelection::NoServer | PairedSelection::Transient => {
            harness_pairing::persist_pairing_waiting(route, daemon, &state_path, previous);
            Ok(ExtensionRouteReply::Waiting)
        }
        PairedSelection::Rejected => Err(MezError::forbidden("Copilot pairing unavailable")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_pairing_route_serializes_only_the_public_contract() {
        for (reply, expected) in [
            (ExtensionRouteReply::Waiting, r#"{"status":"waiting"}"#),
            (
                ExtensionRouteReply::NotManaged,
                r#"{"status":"not-managed"}"#,
            ),
            (
                ExtensionRouteReply::Paired(PairedExtensionRoute {
                    generation: 2,
                    socket: "/tmp/mez/control.sock".into(),
                    status: "paired",
                }),
                r#"{"generation":2,"socket":"/tmp/mez/control.sock","status":"paired"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&reply).unwrap(), expected);
        }
    }
}
