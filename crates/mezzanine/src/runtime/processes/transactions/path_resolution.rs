//! Pane-shell canonical path-resolution transaction dispatch and settlement.
//!
//! Resolution runs through the visible pane execution environment so local,
//! SSH, container, and chroot panes resolve against their own filesystems.
//! Results are cached only under the exact pane environment signature,
//! configuration generation, and bounded request that produced them.

use super::{
    ActionStatus, EventKind, MezError, PaneReadinessState, Result, RunningShellTransactionKind,
    RunningShellTransactionRef, RuntimeSessionService, RuntimeShellTransactionActionFailure,
    ShellTransaction, current_unix_millis, current_unix_seconds, json_escape,
    runtime_pane_readiness_state_name, runtime_random_marker_token,
};
use crate::runtime::RuntimePathResolutionCacheKey;
use mez_agent::ShellClassification;
use mez_mux::process::ShellInputDelivery;

const RUNTIME_PATH_RESOLUTION_TIMEOUT_MS: u64 = 10_000;

/// One cache entry retains both the legacy authority and whether resolution
/// completed without omitting any requested paths.
#[derive(Debug)]
pub(in crate::runtime::processes) struct CachedPanePathResolution {
    scopes: mez_agent::permissions::PathScopes,
    complete: bool,
}

/// Rendered input for one resolver occurrence. Holding this value does not
/// register a transaction, attach a waiter, or lease the pane input stream.
struct PreparedPathResolution {
    marker: String,
    adapter_instance: Option<crate::runtime::PaneProcessInstance>,
    shell_identity: crate::runtime::processes::RuntimePaneShellExecutionIdentity,
    transaction: RunningShellTransactionRef,
    wrapper: ShellInputDelivery,
    receiver_payload: Option<ShellInputDelivery>,
    requires_payload_receiver_ready: bool,
}

/// Action-owned resolver input. Completion contributes cache evidence only;
/// it cannot resume legacy dispatch or confer authority for another phase.
pub(in crate::runtime) struct PreparedBudgetPathResolution {
    prepared: PreparedPathResolution,
    agent_id: String,
    conversation_id: String,
    started_at_unix_seconds: u64,
    deadline_at_unix_millis: u64,
}

impl std::fmt::Debug for PreparedBudgetPathResolution {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("PreparedBudgetPathResolution")
            .finish_non_exhaustive()
    }
}

impl RuntimeSessionService {
    /// Builds the exact cache identity for one pane path-resolution request.
    pub(crate) fn path_resolution_cache_key(
        &self,
        pane_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
    ) -> Option<RuntimePathResolutionCacheKey> {
        let signature = self.pane_environment_signature(pane_id)?;
        Some(RuntimePathResolutionCacheKey {
            pane_id: pane_id.to_string(),
            environment_signature: signature.stable_hash(),
            config_generation: self.session.config_generation,
            request: request.clone(),
        })
    }

    /// Returns cached trusted authority only for the exact current identity.
    pub(crate) fn path_scopes_for_pane_request(
        &self,
        pane_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
    ) -> Result<Option<mez_agent::permissions::PathScopes>> {
        self.cached_path_resolution(pane_id, request)
            .map(|entry| entry.map(|entry| entry.scopes.clone()))
    }

    /// Selects only positive evidence for a staged prerequisite. A fresh
    /// degraded cache hit still serves legacy callers, but is not complete.
    pub(in crate::runtime) fn complete_path_scopes_for_pane_request(
        &self,
        pane_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
    ) -> Result<Option<mez_agent::permissions::PathScopes>> {
        self.cached_path_resolution(pane_id, request).map(|entry| {
            entry
                .filter(|entry| entry.complete)
                .map(|entry| entry.scopes.clone())
        })
    }

    fn cached_path_resolution(
        &self,
        pane_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
    ) -> Result<Option<&CachedPanePathResolution>> {
        let key = self
            .path_resolution_cache_key(pane_id, request)
            .ok_or_else(|| {
                MezError::invalid_state("pane environment is unavailable for path resolution")
            })?;
        if let Some(reason) = self.process.pane_path_scope_failures.get(&key) {
            return Err(MezError::invalid_state(format!(
                "pane path resolution failed: {reason}"
            )));
        }
        Ok(self.process.pane_path_scopes.get(&key))
    }

    /// Dispatches a bounded read-only resolver through the pane shell.
    ///
    /// Returns `true` only when a new transaction was sent. A cached or already
    /// pending identical request returns `false` without duplicating work.
    pub(crate) fn dispatch_path_resolution_to_pane(
        &mut self,
        pane_id: &str,
        request: mez_agent::shell::PanePathResolutionRequest,
    ) -> Result<bool> {
        self.dispatch_path_resolution_to_pane_with_continuation(pane_id, request, None)
    }

    /// Dispatches path resolution retained as a prerequisite of one action.
    pub(crate) fn dispatch_action_path_resolution_to_pane(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        request: mez_agent::shell::PanePathResolutionRequest,
    ) -> Result<bool> {
        self.dispatch_path_resolution_to_pane_with_continuation(
            &turn.pane_id,
            request,
            Some((turn, action_id)),
        )
    }

    /// Dispatches one exact resolver request with an optional action continuation.
    fn dispatch_path_resolution_to_pane_with_continuation(
        &mut self,
        pane_id: &str,
        request: mez_agent::shell::PanePathResolutionRequest,
        continuation: Option<(&mez_agent::AgentTurnRecord, &str)>,
    ) -> Result<bool> {
        let cache_key = self
            .path_resolution_cache_key(pane_id, &request)
            .ok_or_else(|| {
                MezError::invalid_state("pane environment is unavailable for path resolution")
            })?;
        if let Some(reason) = self.process.pane_path_scope_failures.get(&cache_key) {
            return Err(MezError::invalid_state(format!(
                "pane path resolution failed: {reason}"
            )));
        }
        if self.process.pane_path_scopes.contains_key(&cache_key) {
            return Ok(false);
        }
        if let Some(transaction) =
            self.process
                .running_shell_transactions
                .values_mut()
                .find(|transaction| {
                    matches!(
                        &transaction.kind,
                        RunningShellTransactionKind::PathResolution {
                            cache_key: pending,
                            ..
                        } if pending == &cache_key
                    )
                })
        {
            if let Some((turn, action_id)) = continuation {
                let RunningShellTransactionKind::PathResolution {
                    waiters,
                    budget_claimed,
                    ..
                } = &mut transaction.kind
                else {
                    return Err(MezError::invalid_state(
                        "matching path-resolution transaction has the wrong kind",
                    ));
                };
                if *budget_claimed {
                    return Err(MezError::conflict(
                        "path resolution is owned by a staged budget claim",
                    ));
                }
                let waiter = (turn.turn_id.clone(), action_id.to_string());
                if !waiters.contains(&waiter) {
                    waiters.push(waiter);
                }
            }
            return Ok(false);
        }
        let prepared = self.prepare_path_resolution(cache_key, continuation)?;
        self.transfer_prepared_path_resolution(prepared)
    }

    /// Render the exact missing request for an adapter-owned pane. The caller
    /// must acquire a separate writer grant before consuming this preparation.
    pub(in crate::runtime) fn prepare_budget_path_resolution(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
    ) -> Result<PreparedBudgetPathResolution> {
        let key = self
            .path_resolution_cache_key(&turn.pane_id, request)
            .ok_or_else(|| {
                MezError::invalid_state("pane environment is unavailable for path resolution")
            })?;
        let mut prepared = self.prepare_path_resolution(key, Some((turn, action_id)))?;
        let RunningShellTransactionKind::PathResolution {
            waiters,
            budget_claimed,
            ..
        } = &mut prepared.transaction.kind
        else {
            return Err(MezError::invalid_state("expected prepared path resolution"));
        };
        waiters.clear();
        *budget_claimed = true;
        if prepared.adapter_instance.is_none()
            || !self.qualify_prepared_path_resolution(&prepared)?
        {
            return Err(MezError::conflict(
                "path resolution is not pending for this pane adapter",
            ));
        }
        Ok(PreparedBudgetPathResolution {
            prepared,
            agent_id: turn.agent_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            started_at_unix_seconds: turn.started_at_unix_seconds,
            deadline_at_unix_millis: turn.deadline_at_unix_millis,
        })
    }

    /// Consume only the originally rendered request before the original turn
    /// deadline. Staleness means no transaction, lease, or input was admitted.
    pub(in crate::runtime) fn transfer_claimed_budget_path_resolution(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        request: &mez_agent::shell::PanePathResolutionRequest,
        claim: PreparedBudgetPathResolution,
    ) -> Result<()> {
        let prepared = claim.prepared;
        if prepared.transaction.turn_id != turn.turn_id
            || prepared.transaction.pane_id != turn.pane_id
            || claim.agent_id != turn.agent_id
            || claim.conversation_id != turn.conversation_id
            || claim.started_at_unix_seconds != turn.started_at_unix_seconds
            || claim.deadline_at_unix_millis != turn.deadline_at_unix_millis
            || !matches!(&prepared.transaction.kind,
                RunningShellTransactionKind::PathResolution { cache_key, .. } if &cache_key.request == request)
            || !self
                .qualify_prepared_path_resolution(&prepared)
                .unwrap_or(false)
        {
            return Ok(());
        }
        let now = current_unix_millis();
        let Some(timeout_ms) = mez_agent::agent_shell_timeout_ms(
            claim.started_at_unix_seconds,
            claim.deadline_at_unix_millis,
            now,
            Some(RUNTIME_PATH_RESOLUTION_TIMEOUT_MS),
        ) else {
            return Ok(());
        };
        self.enqueue_prepared_path_resolution(prepared, now, timeout_ms)
    }

    fn prepare_path_resolution(
        &self,
        cache_key: RuntimePathResolutionCacheKey,
        continuation: Option<(&mez_agent::AgentTurnRecord, &str)>,
    ) -> Result<PreparedPathResolution> {
        let pane_id = cache_key.pane_id.as_str();
        self.require_pane_ready_for_agent_command(pane_id)?;

        let adapter_instance = self.adapter_owned_pane_process_instance(pane_id);
        let shell_identity = self.shell_execution_identity_for_pane(pane_id)?;
        let classification = shell_identity.classification();
        let command =
            mez_agent::shell::pane_path_resolution_command(&cache_key.request, classification)
                .map_err(|error| MezError::invalid_args(error.message()))?;
        let (turn_id, agent_id, waiters) = continuation.map_or_else(
            || {
                (
                    format!("path-resolution-{pane_id}-{}", current_unix_seconds()),
                    format!("agent-{pane_id}"),
                    Vec::new(),
                )
            },
            |(turn, action_id)| {
                (
                    turn.turn_id.clone(),
                    turn.agent_id.clone(),
                    vec![(turn.turn_id.clone(), action_id.to_string())],
                )
            },
        );
        let marker = runtime_random_marker_token(&format!(
            "path-resolution\0{pane_id}\0{turn_id}\0{}",
            cache_key.environment_signature
        ))?;
        let marker_id = marker.as_str().to_string();
        let transaction = self.configure_shell_transaction_for_pane(
            pane_id,
            ShellTransaction::new(
                marker,
                &turn_id,
                &agent_id,
                pane_id,
                shell_identity.shell_path(),
                command.clone(),
            )?,
        );
        let transaction_input = transaction.render_for_classification_input(classification);
        self.require_generated_shell_input(&transaction_input)?;
        let receiver_payload = (!transaction_input.receiver_payload.is_empty()).then(|| {
            mez_mux::process::ShellInputDelivery::receiver_acknowledged(
                transaction_input.receiver_payload.clone().into_bytes(),
                marker_id.clone(),
                true,
            )
        });
        let mut wrapper = transaction_input.wrapper;
        if !wrapper.ends_with('\n') {
            wrapper.push('\n');
        }
        let requires_payload_receiver_ready =
            classification == ShellClassification::Fish && !transaction_input.payload.is_empty();
        Ok(PreparedPathResolution {
            wrapper: ShellInputDelivery::generated_source_for_transaction(
                wrapper.into_bytes(),
                marker_id.clone(),
            ),
            marker: marker_id.clone(),
            adapter_instance,
            shell_identity,
            receiver_payload,
            requires_payload_receiver_ready,
            transaction: RunningShellTransactionRef {
                turn_id,
                pane_id: pane_id.to_string(),
                kind: RunningShellTransactionKind::PathResolution {
                    cache_key,
                    budget_claimed: false,
                    waiters,
                },
                command,
                // The timeout starts only at registration, not at rendering.
                started_at_unix_ms: 0,
                timeout_ms: Some(RUNTIME_PATH_RESOLUTION_TIMEOUT_MS),
                pending_input_payload: (!transaction_input.payload.is_empty()).then(|| {
                    mez_mux::process::ShellInputDelivery::receiver_acknowledged(
                        transaction_input.payload.into_bytes(),
                        marker_id.clone(),
                        transaction_input.payload_receiver_acknowledgements,
                    )
                }),
                observed_output_bytes: 0,
                observed_output_preview: String::new(),
                observed_output_truncated: false,
            },
        })
    }

    /// Revalidate captured environment, cache and endpoint before installing
    /// the original marker. A stale prepared occurrence cannot attach itself
    /// as a waiter to a newer resolver or acquire a replacement pane lease.
    fn transfer_prepared_path_resolution(
        &mut self,
        prepared: PreparedPathResolution,
    ) -> Result<bool> {
        if !self.qualify_prepared_path_resolution(&prepared)? {
            return Ok(false);
        }
        self.enqueue_prepared_path_resolution(
            prepared,
            current_unix_millis(),
            RUNTIME_PATH_RESOLUTION_TIMEOUT_MS,
        )?;
        Ok(true)
    }

    /// A satisfied cache miss returns false; a changed endpoint or authority
    /// returns an error. Neither case registers a transaction or sends input.
    fn qualify_prepared_path_resolution(&self, prepared: &PreparedPathResolution) -> Result<bool> {
        let pane_id = prepared.transaction.pane_id.as_str();
        let RunningShellTransactionKind::PathResolution { cache_key, .. } =
            &prepared.transaction.kind
        else {
            return Err(MezError::invalid_state(
                "prepared path resolution has the wrong kind",
            ));
        };
        self.require_pane_ready_for_agent_command(pane_id)?;
        if self
            .path_resolution_cache_key(pane_id, &cache_key.request)
            .as_ref()
            != Some(cache_key)
            || self.adapter_owned_pane_process_instance(pane_id) != prepared.adapter_instance
            || prepared
                .adapter_instance
                .as_ref()
                .is_some_and(|instance| !self.pane_process_instance_is_current(instance))
            || self.shell_execution_identity_for_pane(pane_id)? != prepared.shell_identity
            || self.pane_has_running_shell_transaction(pane_id)
        {
            return Err(MezError::conflict(
                "prepared path resolution is no longer eligible",
            ));
        }
        if self
            .path_scopes_for_pane_request(pane_id, &cache_key.request)?
            .is_some()
        {
            return Ok(false);
        }
        self.ensure_new_pane_shell_input_owner(
            &prepared.marker,
            prepared.adapter_instance.as_ref(),
        )?;
        Ok(true)
    }

    /// Runs immediately after qualification. Any failure from here may have
    /// crossed the registration or input boundary and is not a retry signal.
    fn enqueue_prepared_path_resolution(
        &mut self,
        prepared: PreparedPathResolution,
        started_at_unix_ms: u64,
        timeout_ms: u64,
    ) -> Result<()> {
        let PreparedPathResolution {
            marker: marker_id,
            adapter_instance,
            shell_identity: _,
            mut transaction,
            wrapper,
            receiver_payload,
            requires_payload_receiver_ready,
        } = prepared;
        let pane = transaction.pane_id.clone();
        let pane_id = pane.as_str();
        self.remember_mez_wrapper_filter_command(pane_id, &transaction.command);
        let previous = self.pane_readiness_state(pane_id);
        self.set_pane_readiness(pane_id, PaneReadinessState::Busy);
        transaction.started_at_unix_ms = started_at_unix_ms;
        transaction.timeout_ms = Some(timeout_ms);
        self.register_running_shell_transaction(marker_id.clone(), transaction, true);
        if requires_payload_receiver_ready {
            self.require_shell_transaction_payload_receiver_ready(&marker_id);
        }
        if let Some(receiver_payload) = receiver_payload {
            self.register_shell_receiver_payload(&marker_id, receiver_payload);
        }
        let write = match adapter_instance {
            Some(instance) => self.write_pane_shell_delivery_to_instance(instance, wrapper),
            None => self.write_runtime_pane_shell_delivery(pane_id, wrapper),
        };
        if let Err(error) = write {
            self.fail_shell_transactions_for_pane_write_failure(pane_id, error.message())?;
            return Err(error);
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","path_resolution":"sent","marker":"{}","previous_state":"{}"}}"#,
                json_escape(pane_id),
                json_escape(&marker_id),
                runtime_pane_readiness_state_name(previous)
            ),
        )?;
        Ok(())
    }

    /// Allows a test to change the original transfer preconditions after
    /// rendering without changing the normal dispatch path or injecting bytes.
    #[cfg(test)]
    pub(crate) fn transfer_path_resolution_after_for_tests(
        &mut self,
        pane_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
        before_transfer: impl FnOnce(&mut Self),
    ) -> Result<bool> {
        let key = self
            .path_resolution_cache_key(pane_id, request)
            .ok_or_else(|| {
                MezError::invalid_state("fixture path resolution cache key unavailable")
            })?;
        let prepared = self.prepare_path_resolution(key, None)?;
        before_transfer(self);
        self.transfer_prepared_path_resolution(prepared)
    }

    /// Resumes every waiting action after successful or restrictive resolution.
    ///
    /// A stale cache identity remains fatal because it cannot safely attribute
    /// authority to the active pane environment.
    pub(crate) fn settle_action_path_resolution_transaction(
        &mut self,
        marker: &str,
        transaction: &RunningShellTransactionRef,
        cache_key: &RuntimePathResolutionCacheKey,
        waiters: &[(String, String)],
    ) -> Result<usize> {
        match self.path_scopes_for_pane_request(&transaction.pane_id, &cache_key.request) {
            Ok(Some(_)) => {
                for turn_id in waiters
                    .iter()
                    .map(|(turn_id, _)| turn_id)
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    let _ = self.dispatch_stored_running_shell_actions(turn_id)?;
                }
                Ok(1)
            }
            Ok(None) => self.fail_action_path_resolution_waiters(
                marker,
                transaction,
                waiters,
                ActionStatus::Failed,
                "bubblewrap_path_resolution_stale",
                "Bubblewrap action path resolution completed for a stale pane environment",
            ),
            Err(error) => self.fail_action_path_resolution_waiters(
                marker,
                transaction,
                waiters,
                ActionStatus::Failed,
                "bubblewrap_path_resolution_failed",
                error.message(),
            ),
        }
    }

    /// Settles still-bound legacy waiters without touching the replacement adapter.
    pub(super) fn settle_stale_path_resolution_waiters(
        &mut self,
        marker: &str,
        transaction: &RunningShellTransactionRef,
        waiters: &[(String, String)],
    ) -> Result<()> {
        // Only a still-bound original turn may receive the unissued action
        // failure. Never retry the resolver or change the new endpoint.
        let live_waiters = waiters
            .iter()
            .filter(|(turn_id, action_id)| {
                self.agent_turn_ledger().turn(turn_id).is_some_and(|turn| {
                    turn.pane_id == transaction.pane_id
                        && turn.state == mez_agent::AgentTurnState::Running
                        && self
                            .agent_shell_store()
                            .get(&turn.pane_id)
                            .is_some_and(|session| {
                                session.session_id == turn.conversation_id
                                    && session.running_turn_id.as_deref() == Some(turn_id.as_str())
                            })
                        && self
                            .agent_turn_executions()
                            .get(turn_id)
                            .is_some_and(|execution| {
                                execution.action_results.iter().any(|result| {
                                    result.action_id == *action_id
                                        && result.status == ActionStatus::Running
                                })
                            })
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        self.fail_action_path_resolution_waiters(
            marker,
            transaction,
            &live_waiters,
            ActionStatus::Failed,
            "bubblewrap_path_resolution_stale",
            "Bubblewrap path resolution lost its original pane adapter before completion",
        )?;
        Ok(())
    }

    /// Resumes actions after a resolver safely degraded to reduced authority.
    pub(crate) fn resume_action_path_resolution_waiters(
        &mut self,
        waiters: &[(String, String)],
    ) -> Result<()> {
        for turn_id in waiters
            .iter()
            .map(|(turn_id, _)| turn_id)
            .collect::<std::collections::BTreeSet<_>>()
        {
            let _ = self.dispatch_stored_running_shell_actions(turn_id)?;
        }
        Ok(())
    }

    /// Settles all actions whose shared path-resolution prerequisite failed.
    pub(crate) fn fail_action_path_resolution_waiters(
        &mut self,
        marker: &str,
        transaction: &RunningShellTransactionRef,
        waiters: &[(String, String)],
        status: ActionStatus,
        code: &str,
        message: &str,
    ) -> Result<usize> {
        let timed_out = status == ActionStatus::TimedOut;
        let message = crate::security::sandbox::bubblewrap_failure_remediation(message);
        let terminal_observation = serde_json::json!({
            "source": "pty",
            "stream": "pty_combined",
            "marker": marker,
            "exit_code": null,
            "timed_out": timed_out,
            "combined_output_bytes": transaction.observed_output_bytes,
            "boundary_state": "bubblewrap-path-resolution-failed",
            "output_truncated": transaction.observed_output_truncated
        });
        let mut waiters_by_turn = std::collections::BTreeMap::<String, Vec<String>>::new();
        for (turn_id, action_id) in waiters {
            waiters_by_turn
                .entry(turn_id.clone())
                .or_default()
                .push(action_id.clone());
        }
        let mut settled = 0;
        for (turn_id, action_ids) in waiters_by_turn {
            let mut waiter_transaction = transaction.clone();
            waiter_transaction.turn_id = turn_id;
            let failures = action_ids
                .into_iter()
                .map(|action_id| RuntimeShellTransactionActionFailure {
                    action_id,
                    status,
                    code: code.to_string(),
                    message: message.clone(),
                    sent_to_pane: false,
                    terminal_observation: terminal_observation.clone(),
                    trace_reason: code.to_string(),
                })
                .collect();
            settled +=
                self.fail_running_shell_transaction_actions(&waiter_transaction, marker, failures)?;
        }
        Ok(settled)
    }

    /// Settles one internal path-resolution transaction and caches only fresh,
    /// independently validated pane-shell evidence.
    pub(crate) fn observe_path_resolution_transaction_end(
        &mut self,
        marker: &str,
        pane_id: &str,
        exit_code: i32,
        cache_key: RuntimePathResolutionCacheKey,
        observed_output_preview: &str,
        observed_output_truncated: bool,
    ) -> Result<usize> {
        let mut outcome = "failed";
        let mut failure_reason = None;
        if exit_code == 0 && !observed_output_truncated {
            let current_key = self.path_resolution_cache_key(pane_id, &cache_key.request);
            if current_key.as_ref() == Some(&cache_key) {
                let resolved = mez_agent::shell::parse_pane_path_resolution_output(
                    observed_output_preview,
                    &cache_key.request,
                )
                .map_err(|error| error.message().to_string())
                .and_then(|parsed| {
                    parsed
                        .into_outcome(&cache_key.request)
                        .map_err(|error| error.message().to_string())
                });
                match resolved {
                    Ok(resolved) => {
                        for (path, reason) in &resolved.unavailable_paths {
                            self.append_sandbox_mapping_warning_once(
                                pane_id,
                                &format!("path:{}:{reason}", path),
                                &format!("path `{path}` ({reason})"),
                            )?;
                        }
                        self.process.pane_path_scope_failures.remove(&cache_key);
                        let complete = resolved.unavailable_paths.is_empty();
                        self.process.pane_path_scopes.insert(
                            cache_key.clone(),
                            CachedPanePathResolution {
                                scopes: resolved.scopes,
                                complete,
                            },
                        );
                        outcome = if complete { "completed" } else { "degraded" };
                    }
                    Err(reason) => failure_reason = Some(reason),
                }
            } else {
                outcome = "stale";
            }
        } else if observed_output_truncated {
            outcome = "truncated";
            failure_reason = Some("resolver output was truncated".to_string());
        } else {
            failure_reason = Some(format!("resolver exited with status {exit_code}"));
        }
        if let Some(reason) = failure_reason
            && self
                .path_resolution_cache_key(pane_id, &cache_key.request)
                .as_ref()
                == Some(&cache_key)
        {
            self.process.pane_path_scope_failures.remove(&cache_key);
            let current_directory = self
                .pane_environment_signature(pane_id)
                .map(|signature| signature.working_directory.clone())
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "pane environment became unavailable during path resolution",
                    )
                })?;
            let scopes = mez_agent::permissions::PathScopes::try_shell_resolved(
                current_directory,
                Vec::new(),
                Vec::new(),
                Default::default(),
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            self.process.pane_path_scopes.insert(
                cache_key,
                CachedPanePathResolution {
                    scopes,
                    complete: false,
                },
            );
            self.append_sandbox_mapping_warning_once(
                pane_id,
                &format!("path-resolution:{reason}"),
                &format!("configured paths could not be resolved ({reason})"),
            )?;
            outcome = "degraded";
        }
        if self.pane_readiness_state(pane_id) == PaneReadinessState::Busy {
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","path_resolution":"{}","marker":"{}","exit_code":{},"output_truncated":{}}}"#,
                json_escape(pane_id),
                outcome,
                json_escape(marker),
                exit_code,
                observed_output_truncated
            ),
        )?;
        Ok(1)
    }

    /// Degrades one failed resolver transaction to empty filesystem authority.
    pub(crate) fn fail_path_resolution_transaction(
        &mut self,
        marker: &str,
        transaction: &RunningShellTransactionRef,
        reason: &str,
    ) -> Result<()> {
        if let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transaction.kind
            && self
                .path_resolution_cache_key(&transaction.pane_id, &cache_key.request)
                .as_ref()
                == Some(cache_key)
        {
            self.process.pane_path_scope_failures.remove(cache_key);
            let current_directory = self
                .pane_environment_signature(&transaction.pane_id)
                .map(|signature| signature.working_directory.clone())
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "pane environment became unavailable during path resolution",
                    )
                })?;
            let scopes = mez_agent::permissions::PathScopes::try_shell_resolved(
                current_directory,
                Vec::new(),
                Vec::new(),
                Default::default(),
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            self.process.pane_path_scopes.insert(
                cache_key.clone(),
                CachedPanePathResolution {
                    scopes,
                    complete: false,
                },
            );
            self.append_sandbox_mapping_warning_once(
                &transaction.pane_id,
                &format!("path-resolution:{reason}"),
                &format!("configured paths could not be resolved ({reason})"),
            )?;
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","path_resolution":"degraded","marker":"{}","reason":"{}"}}"#,
                json_escape(&transaction.pane_id),
                json_escape(marker),
                json_escape(reason)
            ),
        )?;
        Ok(())
    }

    /// Degrades an expired resolver to empty authority and resumes its waiters.
    pub(crate) fn expire_path_resolution_transaction(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        timeout_ms: u64,
        elapsed_ms: u64,
    ) -> Result<()> {
        self.interrupt_shell_transaction_pane(&transaction.pane_id)?;
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Ready);
        self.fail_path_resolution_transaction(
            marker,
            &transaction,
            &format!("timed out after {elapsed_ms} ms (limit {timeout_ms} ms)"),
        )?;
        self.append_agent_trace_turn_event(
            &transaction.pane_id,
            &transaction.turn_id,
            &format!(
                "pane_readiness {} -> ready reason=path_resolution_degraded marker={}",
                runtime_pane_readiness_state_name(previous),
                marker
            ),
        )?;
        if let RunningShellTransactionKind::PathResolution { waiters, .. } = &transaction.kind {
            self.resume_action_path_resolution_waiters(waiters)?;
        }
        Ok(())
    }

    /// Degrades a resolver whose input could not be written to empty authority.
    pub(crate) fn fail_path_resolution_for_pane_write_failure(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        error: &str,
    ) -> Result<()> {
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Ready);
        self.fail_path_resolution_transaction(
            marker,
            &transaction,
            &format!("pane input write failed: {error}"),
        )?;
        self.append_agent_trace_turn_event(
            &transaction.pane_id,
            &transaction.turn_id,
            &format!(
                "pane_readiness {} -> ready reason=path_resolution_degraded marker={}",
                runtime_pane_readiness_state_name(previous),
                marker
            ),
        )?;
        if let RunningShellTransactionKind::PathResolution { waiters, .. } = &transaction.kind {
            self.resume_action_path_resolution_waiters(waiters)?;
        }
        Ok(())
    }
}
