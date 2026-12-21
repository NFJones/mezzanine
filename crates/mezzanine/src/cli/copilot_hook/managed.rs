//! Managed classic callbacks retain only normalized live metadata. The fixed
//! relinker runs under the same daemon, not a pane, and selection supplies no
//! enrollment authority. Only a matching applied receipt or recorded gap
//! retires an entry. Transport and uncertain storage outcomes keep it queued.

use super::{MezError, Observation, Result, pairing, project, read_input_from};
use crate::integrations::copilot_paired_hook::{HookEvent, HookReceipt, METHOD, RELINKER_COMMAND};
use crate::integrations::harness_pairing::{self, PairingRoute, PairingState, SpoolAppendError};
use crate::runtime::current_effective_uid;
use mez_mux::process::ProcessParentIdentity;
use serde::Deserialize;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const RPC_ID: &str = "copilot-paired-hook";
const PROBE_BUDGET: Duration = Duration::from_secs(2);

impl From<Observation> for HookEvent {
    fn from(value: Observation) -> Self {
        Self {
            event_id: format!("{:032x}", rand::random::<u128>()),
            external_session_id: value.session,
            timestamp: value.timestamp,
            event: value.event.into(),
            session_boundary: value.boundary.map(str::to_owned),
        }
    }
}

fn request(event: &HookEvent, state: &PairingState, server: &str) -> Result<String> {
    let mut params = serde_json::to_value(event)
        .map_err(|_| MezError::invalid_state("Copilot outbox encoding unavailable"))?;
    params["pairing_generation"] = state.generation.into();
    params["server_instance"] = server.into();
    Ok(json!({"jsonrpc":"2.0", "id":RPC_ID, "method":METHOD, "params":params}).to_string())
}

fn diagnostic(route: &PairingRoute, daemon: &ProcessParentIdentity, code: &str) {
    let _ = harness_pairing::write_diagnostic(
        &route.root,
        current_effective_uid(),
        daemon.process_id,
        daemon.start_token,
        code,
    );
}

/// Emit no receipt or diagnostic to the vendor. The relinker, not the
/// one-second callback, owns route probes and exchanges.
pub(super) fn observe(event: &str, daemon: &ProcessParentIdentity) {
    let Ok(bytes) = read_input_from(&std::io::stdin()) else {
        return;
    };
    let Ok(Some(observation)) = project(event, &bytes) else {
        return;
    };
    drop(bytes);
    let Ok(route) = pairing::route_context(daemon) else {
        return;
    };
    if pairing::observe_classic_daemon().ok().flatten().as_ref() != Some(daemon) {
        return;
    }
    let Ok(payload) = serde_json::to_value(HookEvent::from(observation)) else {
        return;
    };
    let uid = current_effective_uid();
    let deadline = std::time::Instant::now() + Duration::from_millis(30);
    let _wake = loop {
        match harness_pairing::try_copilot_wake_lock(&route.root, uid, daemon) {
            Ok(Some(lock)) => break lock,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(None) => {
                diagnostic(&route, daemon, "spool-writer-busy");
                return;
            }
            Err(_) => {
                diagnostic(&route, daemon, "spool-write-unavailable");
                return;
            }
        }
    };
    if let Err(error) = harness_pairing::write_spool_payload(
        &route.root,
        uid,
        daemon.process_id,
        daemon.start_token,
        &payload,
    ) {
        diagnostic(
            &route,
            daemon,
            match error {
                SpoolAppendError::Busy => "spool-writer-busy",
                SpoolAppendError::Full => "spool-overflow",
                SpoolAppendError::Unavailable => "spool-write-unavailable",
            },
        );
    }
    harness_pairing::spawn_pairing_worker(&route.root, uid, daemon, RELINKER_COMMAND);
}

pub(super) fn run_worker() -> u8 {
    let run = || -> Result<()> {
        let daemon = pairing::observe_classic_daemon()?
            .ok_or_else(|| MezError::forbidden("Copilot relinker ancestry unavailable"))?;
        let route = pairing::route_context(&daemon)?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(worker(&route, &daemon))
    };
    u8::from(run().is_err())
}

async fn worker(route: &PairingRoute, daemon: &ProcessParentIdentity) -> Result<()> {
    let uid = current_effective_uid();
    let Some(relink) = harness_pairing::try_copilot_relink_lock(&route.root, uid, daemon)? else {
        return Ok(());
    };
    // An idle relinker can exit before its daemon does. Reclaim those dead
    // incarnations when a later qualified relinker starts, not in the hook.
    harness_pairing::groom_dead_pairing_records(&route.root, uid);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut delay = Duration::from_millis(100);
    let mut idle = false;
    loop {
        if !harness_pairing::process_matches_identity(daemon.process_id, daemon.start_token) {
            harness_pairing::groom_dead_pairing_records(&route.root, uid);
            break;
        }
        let outcome = tokio::time::timeout_at(deadline, drain(route, daemon)).await;
        match outcome {
            Ok(Ok(true)) if idle => {
                if let Some(_wake) =
                    harness_pairing::try_copilot_wake_lock(&route.root, uid, daemon)?
                    && harness_pairing::read_spool_payloads(
                        &route.root,
                        uid,
                        daemon.process_id,
                        daemon.start_token,
                    )?
                    .is_empty()
                {
                    let marker = harness_pairing::worker_lock_path(
                        &route.root,
                        uid,
                        daemon.process_id,
                        daemon.start_token,
                    );
                    match std::fs::remove_file(marker) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                    // The next enqueuer may launch as soon as the wake lock
                    // releases; release the singleton first.
                    drop(relink);
                    return Ok(());
                }
            }
            Ok(Ok(true)) => {
                idle = true;
                delay = Duration::from_millis(300);
            }
            Ok(Ok(false)) => {
                idle = false;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
            Ok(Err(error)) => {
                diagnostic(route, daemon, "pairing-storage-unavailable");
                return Err(error);
            }
            Err(_) => break,
        }
        let wake = (tokio::time::Instant::now() + delay).min(deadline);
        tokio::time::sleep_until(wake).await;
        if wake == deadline {
            break;
        }
    }
    if harness_pairing::process_matches_identity(daemon.process_id, daemon.start_token)
        && !harness_pairing::read_spool_payloads(
            &route.root,
            uid,
            daemon.process_id,
            daemon.start_token,
        )?
        .is_empty()
    {
        diagnostic(route, daemon, "spool-delivery-window-exhausted");
    }
    Ok(())
}

async fn drain(route: &PairingRoute, daemon: &ProcessParentIdentity) -> Result<bool> {
    let uid = current_effective_uid();
    let Some(_delivery) = harness_pairing::try_delivery_lock(&route.root, uid, daemon)? else {
        return Ok(false);
    };
    let entries = harness_pairing::read_spool_payloads(
        &route.root,
        uid,
        daemon.process_id,
        daemon.start_token,
    )?;
    if entries.is_empty() {
        return Ok(true);
    }
    let revalidate = || Ok(pairing::observe_classic_daemon()?.as_ref() == Some(daemon));
    let Some(state) = pairing::select_locked_route(route, daemon, PROBE_BUDGET, revalidate).await?
    else {
        diagnostic(route, daemon, "waiting-for-server");
        return Ok(false);
    };
    deliver_locked(route, daemon, &state, entries, revalidate).await
}

/// Retry one existing entry. The route probe owns the delivery lock and has
/// just published this destination; no worker marker or new event is created.
#[cfg(target_os = "linux")]
pub(super) async fn retry_spool_head(
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
    state: &PairingState,
    revalidate: impl Fn() -> Result<bool>,
) -> Result<bool> {
    let entries = harness_pairing::read_spool_payloads(
        &route.root,
        current_effective_uid(),
        daemon.process_id,
        daemon.start_token,
    )?;
    if entries.is_empty() {
        return Ok(true);
    }
    deliver_locked(
        route,
        daemon,
        state,
        entries.into_iter().take(1),
        revalidate,
    )
    .await
}

async fn deliver_locked(
    route: &PairingRoute,
    daemon: &ProcessParentIdentity,
    state: &PairingState,
    entries: impl IntoIterator<Item = (std::path::PathBuf, serde_json::Value)>,
    revalidate: impl Fn() -> Result<bool>,
) -> Result<bool> {
    let (Some(socket), Some(server)) = (&state.current_socket, &state.current_server) else {
        return Err(MezError::invalid_state(
            "Copilot selected route unavailable",
        ));
    };
    diagnostic(
        route,
        daemon,
        match &route.original_server {
            Some(original) if original == server => "paired-original",
            None if state.generation == 1 => "no-original",
            _ => "rehomed",
        },
    );
    for (path, value) in entries {
        let observation: HookEvent = serde_json::from_value(value)
            .map_err(|_| MezError::invalid_state("Copilot outbox entry unavailable"))?;
        if !observation.valid() || !revalidate()? {
            return Err(MezError::forbidden(
                "Copilot outbox owner or entry unavailable",
            ));
        }
        let body = request(&observation, state, server)?;
        let Ok(reply) = super::super::harness_event::exchange_paired_result(
            Path::new(socket),
            &body,
            RPC_ID,
            server,
        )
        .await
        else {
            return Ok(false);
        };
        if !HookReceipt::deserialize(&reply)
            .is_ok_and(|receipt| receipt.settles(&observation, state.generation, server))
        {
            return Ok(false);
        }
        harness_pairing::remove_copilot_spool_payload(&path)?;
    }
    // An append may have happened during delivery; let the worker check again.
    Ok(false)
}
