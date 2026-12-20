//! Managed classic callbacks retain only normalized live metadata. The fixed
//! relinker runs under the same daemon, not a pane, and selection supplies no
//! enrollment authority. Only a matching durable ACK retires an entry.

use super::{MezError, Observation, Result, pairing, project, read_input_from};
use crate::integrations::harness_pairing::{self, PairingRoute, PairingState, SpoolAppendError};
use crate::runtime::current_effective_uid;
use mez_mux::process::ProcessParentIdentity;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

const RPC_ID: &str = "copilot-paired-hook";
const WORKER: &std::ffi::CStr = c"copilot-pairing-worker";
const PROBE_BUDGET: Duration = Duration::from_secs(2);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QueuedHook {
    event_id: String,
    external_session_id: String,
    timestamp: u64,
    event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_boundary: Option<String>,
}

impl From<Observation> for QueuedHook {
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

impl QueuedHook {
    fn valid(&self) -> bool {
        let session = &self.external_session_id;
        self.event_id.len() == 32
            && self
                .event_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && !session.is_empty()
            && session.len() <= 128
            && session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
            && (1..=9_007_199_254_740_991).contains(&self.timestamp)
            && match self.event.as_str() {
                "sessionStart" => matches!(
                    self.session_boundary.as_deref(),
                    Some("startup" | "resume" | "new")
                ),
                "userPromptSubmitted"
                | "preToolUse"
                | "postToolUse"
                | "permission_prompt"
                | "elicitation_dialog"
                | "agentStop"
                | "errorOccurred"
                | "sessionEnd" => self.session_boundary.is_none(),
                _ => false,
            }
    }

    fn request(&self, state: &PairingState, server: &str) -> Result<String> {
        let mut params = serde_json::to_value(self)
            .map_err(|_| MezError::invalid_state("Copilot outbox encoding unavailable"))?;
        params["pairing_generation"] = state.generation.into();
        params["server_instance"] = server.into();
        Ok(json!({"jsonrpc":"2.0", "id":RPC_ID, "method":"agent/external/copilot-paired-hook", "params":params}).to_string())
    }

    fn acknowledged(&self, reply: &Value, state: &PairingState, server: &str) -> bool {
        reply.as_object().is_some_and(|object| object.len() == 6)
            && reply["protocol"] == "copilot-paired-hook/1"
            && reply["durable"] == true
            && reply["event_id"] == self.event_id
            && reply["external_session_id"] == self.external_session_id
            && reply["pairing_generation"].as_u64() == Some(state.generation)
            && reply["server_instance"] == server
    }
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
    let Ok(payload) = serde_json::to_value(QueuedHook::from(observation)) else {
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
    harness_pairing::spawn_pairing_worker(&route.root, uid, daemon, WORKER);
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
        let observation: QueuedHook = serde_json::from_value(value)
            .map_err(|_| MezError::invalid_state("Copilot outbox entry unavailable"))?;
        if !observation.valid() || !revalidate()? {
            return Err(MezError::forbidden(
                "Copilot outbox owner or entry unavailable",
            ));
        }
        let body = observation.request(&state, server)?;
        let Ok(reply) =
            super::super::harness_event::exchange_result(Path::new(socket), &body, RPC_ID).await
        else {
            return Ok(false);
        };
        if !observation.acknowledged(&reply, &state, server) {
            return Ok(false);
        }
        harness_pairing::remove_spool_payload(&path)?;
    }
    // An append may have happened during delivery; let the worker check again.
    Ok(false)
}
