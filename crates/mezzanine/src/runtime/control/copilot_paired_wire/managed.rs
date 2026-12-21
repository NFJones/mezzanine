//! Settles managed callbacks only under the verified daemon route lock. The
//! classic lifecycle run and concrete extension writer are independent fences.

use super::{Callback, Event, lifecycle, observer, status};
use crate::error::{MezError, Result};
use crate::integrations::copilot_paired_hook::HookEvent;
use crate::integrations::copilot_topology::extension_writer::ExtensionWriter;
use crate::integrations::harness_pairing;
use crate::runtime::control::external_usage::copilot_terminal_report;
use crate::runtime::{UnixOriginProcess, current_unix_seconds};
use crate::storage::token_usage::{
    ExternalUsageCommit, NativeSourceKind, NativeSourceWitness, TokenUsageStore,
    native_accounting_source_key,
};
use mez_agent::ModelTokenUsageKey;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

pub(super) struct Settlement {
    pub(super) receipt: Value,
    pub(super) status: Option<status::Update>,
    pub(super) checkpoint: Option<(ModelTokenUsageKey, ExternalUsageCommit)>,
}

pub(super) fn settle(
    root: &Path,
    origin: &Arc<UnixOriginProcess>,
    writer: &ExtensionWriter,
    store: Option<&TokenUsageStore>,
    callback: Callback,
    server: &str,
    check_deadline: impl Fn() -> Result<()>,
) -> Result<Settlement> {
    let Callback {
        pairing_generation,
        external_session_id: session,
        event,
    } = callback;
    writer.revalidate_session(origin, &session)?;
    let boot = crate::host::native_clock::native_boot_uuid()
        .ok_or_else(|| MezError::invalid_state("Copilot boot identity unavailable"))?;
    let uid = origin.uid();
    let daemon = writer.daemon();
    let association =
        harness_pairing::digest(&["copilot-lifecycle-association/1", &writer.route().token]);
    let life_path = lifecycle::path(root, uid, daemon.process_id, daemon.start_token, &boot);
    let run = lifecycle::read_session(&life_path, &association, pairing_generation, &session)?
        .ok_or_else(|| MezError::invalid_state("Copilot classic session not yet observed"))?;
    let source = lifecycle::source_id(
        &boot,
        uid,
        daemon.process_id,
        daemon.start_token,
        &association,
        &session,
    );
    let precommit = || {
        check_deadline()?;
        writer.revalidate_session(origin, &session)?;
        require_settled_boundaries(root, uid, daemon, &session, run.timestamp)?;
        check_deadline()
    };
    require_settled_boundaries(root, uid, daemon, &session, run.timestamp)?;
    let ended = run.phase == lifecycle::Phase::Ended;
    // The next host can start while its classic Start is still in the FIFO.
    // Only native birth evidence distinguishes it from the retired run here.
    if ended
        && matches!(event, Event::Attach)
        && matches!(run.end_fence, Some(lifecycle::EndFence::Tick(end)) if origin.identity.start_token > end)
    {
        precommit()?;
        return Err(MezError::invalid_state(
            "Copilot classic session not yet observed",
        ));
    }
    let prior_host = if ended {
        false
    } else {
        match run.end_fence {
            Some(lifecycle::EndFence::Tick(end)) => origin.identity.start_token <= end,
            None if run.run == 1 => false,
            _ => {
                return Err(MezError::invalid_state(
                    "Copilot observer run boundary unavailable",
                ));
            }
        }
    };
    if ended || prior_host {
        precommit()?;
        if prior_host && matches!(event, Event::Attach) {
            harness_pairing::write_diagnostic(
                root,
                uid,
                daemon.process_id,
                daemon.start_token,
                "observer-run-boundary-gap",
            )?;
        }
        return Ok(Settlement {
            receipt: json!({"observer_retired": true, "pairing_generation": pairing_generation}),
            status: ended.then_some(status::Update::Lifecycle {
                source,
                phase: run.phase,
                run: run.run,
                generation: pairing_generation,
            }),
            checkpoint: None,
        });
    }

    let path = harness_pairing::state_directory(root).join(format!(
        "{uid}-{}-{}-copilot-observers-{boot}.json",
        daemon.process_id, daemon.start_token
    ));
    let mut observers = observer::Observers::load(&path, &association)?;
    let now = current_unix_seconds();
    let mut checkpoint = None;
    let mut reply = match event {
        Event::Attach => {
            let binding =
                observers.attach(&session, pairing_generation, run.run, &origin.identity, now)?;
            let reply = json!({
                "protocol":"external-agent/1", "registered":true, "controls":[], "agent_id":source,
                "generation":run.run, "run_id":run.run, "observer_epoch":binding.epoch,
                "observer_witness":binding.witness, "observer_instance":"copilot-managed-hooks-1",
                "external_session_id":session, "usage":"unavailable-source-continuity",
                "observer_transport":"unavailable-curated-freshness",
                "expires_at_unix_seconds":binding.expires, "lease_seconds":observer::LEASE_SECONDS,
            });
            precommit()?;
            observers.save(&path)?;
            reply
        }
        Event::Pulse { observer, sequence } => {
            let binding = observers
                .select(
                    &session,
                    pairing_generation,
                    run.run,
                    &origin.identity,
                    &observer,
                    now,
                )
                .ok_or_else(|| MezError::conflict("Copilot observer binding unavailable"))?;
            let changed = binding.pulse(&observer, sequence, now)?;
            precommit()?;
            observers.save(&path)?;
            json!({"observed":true,"sequence":sequence,"changed":changed})
        }
        Event::Gap { observer, reason } => {
            let binding = observers
                .select(
                    &session,
                    pairing_generation,
                    run.run,
                    &origin.identity,
                    &observer,
                    now,
                )
                .filter(|binding| binding.proven())
                .ok_or_else(|| MezError::conflict("Copilot observer pulse unavailable"))?;
            binding.gap.get_or_insert(reason);
            precommit()?;
            observers.save(&path)?;
            json!({"observed":true,"reason":reason})
        }
        Event::Terminal {
            observer,
            call_id,
            model,
            counters,
        } => {
            observers
                .select(
                    &session,
                    pairing_generation,
                    run.run,
                    &origin.identity,
                    &observer,
                    now,
                )
                .filter(|binding| binding.proven())
                .ok_or_else(|| MezError::conflict("Copilot observer pulse unavailable"))?;
            let store = store
                .ok_or_else(|| MezError::invalid_state("Copilot durable storage unavailable"))?;
            if store != &TokenUsageStore::under_config_root(root) {
                return Err(MezError::conflict("Copilot accounting root changed"));
            }
            let key = native_accounting_source_key(
                "copilot",
                NativeSourceWitness {
                    boot: &boot,
                    uid,
                    root: (daemon.process_id, daemon.start_token),
                    producer: (daemon.process_id, 0, daemon.start_token),
                    kind: NativeSourceKind::Socket,
                    session: &session,
                },
            )?;
            precommit()?;
            let owner = store.external_source_owner(&key)?;
            let report = copilot_terminal_report(uid, owner, &call_id, model, counters, now)?;
            precommit()?;
            let commit = store.ingest_copilot_terminal(&report, uid, &call_id, now)?;
            checkpoint = commit
                .projection()
                .cloned()
                .map(|commit| (report.model.clone(), commit));
            json!({"accepted":true,"durable":true,"applied":commit.applied(),"revision":commit.revision(),
                "coverage":{"source":"terminal-observation-external-reported", "origin":"unattributed",
                    "reasoning_known":report.counters.reasoning_tokens.is_some()}})
        }
        Event::Hook { .. } => return Err(super::invalid()),
    };
    precommit()?;
    reply["pairing_generation"] = pairing_generation.into();
    let update = observers
        .binding(&session)
        .filter(|binding| binding.proven())
        .and_then(|binding| {
            let route = status::RouteWatch::capture(&harness_pairing::state_file_path(
                root,
                uid,
                daemon.process_id,
                daemon.start_token,
            ))?;
            Some(status::Update::Observer(Box::new(status::Row {
                source,
                session,
                phase: run.phase,
                run: run.run,
                epoch: binding.epoch,
                generation: pairing_generation,
                expires: binding.expires,
                original: writer.route().original_server.clone(),
                server: server.into(),
                route,
                daemon: writer.daemon_lifetime(),
                writer: Arc::clone(origin),
                gap: binding.gap,
            })))
        });
    Ok(Settlement {
        receipt: reply,
        status: update,
        checkpoint,
    })
}

/// Under the route lock, take a brief snapshot against classic enqueue. A
/// boundary already published to the FIFO can hide a newer run even when the
/// current durable row still looks healthy. Never hold the wake lock over I/O
/// that commits observer or accounting state.
fn require_settled_boundaries(
    root: &Path,
    uid: u32,
    daemon: &mez_mux::process::ProcessParentIdentity,
    session: &str,
    settled_timestamp: u64,
) -> Result<()> {
    let pending = || MezError::invalid_state("Copilot classic lifecycle settlement pending");
    let _enqueue =
        harness_pairing::try_copilot_wake_lock(root, uid, daemon)?.ok_or_else(pending)?;
    for (_, value) in
        harness_pairing::read_spool_payloads(root, uid, daemon.process_id, daemon.start_token)?
    {
        let event: HookEvent = serde_json::from_value(value).map_err(|_| pending())?;
        if !event.valid()
            || (event.external_session_id == session
                && event.timestamp > settled_timestamp
                && matches!(event.event.as_str(), "sessionStart" | "sessionEnd"))
        {
            return Err(pending());
        }
    }
    Ok(())
}
