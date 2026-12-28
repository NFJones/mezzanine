//! Local delay checks for original tracked waits. A delay is not a reply,
//! retirement, or progress witness and cannot consume the selected request.

use super::*;

const REASSESS_AFTER_MS: u64 = 120_000;
const MAX_DUE_PER_SWEEP: usize = 32;
const RECENT_PROGRESS: usize = 16;

/// Bounded receipt owned by the original accepted recipient and current
/// progress epoch. It is deliberately not a request outcome or a context pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DelayReceipt {
    /// No delay decision has been made for this progress epoch.
    Unchecked,
    /// The decision is retained; queue or context admission may still fail.
    Pending,
    /// Context admission failed and the diagnostic has already been reported.
    ContextRefused,
    /// The original wait was settled and offered once for fair reacquisition.
    Offered,
}

impl RuntimeSessionService {
    /// Starts the clock only at an actual peer wait park. Rearming on the same
    /// selection does not replace its original clock or spent allowance.
    pub(in crate::runtime::agent) fn record_request_stall_park(&mut self, id: &str, now_ms: u64) {
        if let Some(edge) = self.agent.request_waits.edges.get_mut(id) {
            edge.stall_parked_at_ms.get_or_insert(now_ms);
            edge.stall_deferred_epoch = None;
            self.agent.request_waits.cycles.invalidate();
        }
    }

    /// Reopens local checks after a settlement that may have cleared a hold.
    /// This is not a progress witness and cannot renew a spent allowance.
    pub(crate) fn note_request_stall_settlement(&mut self) {
        let waits = &mut self.agent.request_waits;
        waits.stall_settlement_epoch = waits.stall_settlement_epoch.wrapping_add(1);
        waits.cycles.recheck();
    }

    /// Lets the actor distinguish a real settlement from a read-only request.
    pub(crate) fn request_stall_settlement_epoch(&self) -> u64 {
        self.agent.request_waits.stall_settlement_epoch
    }

    /// Returns the clock captured by the production park transition.
    #[cfg(test)]
    pub(crate) fn request_stall_park_time_for_test(&self, id: &str) -> Option<u64> {
        self.agent.request_waits.edges.get(id)?.stall_parked_at_ms
    }

    /// Sets the independent stall clock for a fixture testing wire expiry.
    #[cfg(test)]
    pub(crate) fn set_request_stall_park_time_for_test(&mut self, id: &str, now_ms: u64) {
        self.agent
            .request_waits
            .edges
            .get_mut(id)
            .unwrap()
            .stall_parked_at_ms = Some(now_ms);
    }

    /// Returns the qualified progress clock without exposing private digests.
    #[cfg(test)]
    pub(crate) fn request_stall_progress_time_for_test(&self, id: &str) -> Option<u64> {
        let waits = &self.agent.request_waits;
        let edge = waits.edges.get(id)?;
        Some(
            waits
                .recipients
                .get(&edge.generation)?
                .get(edge.recipient)?
                .stall_progress_at_ms,
        )
    }

    /// Records newly committed work only for outstanding accepted recipients
    /// with the original registration and current native conversation. Exact
    /// owned attempts must also match; a later child task is not their progress.
    pub(in crate::runtime::agent) fn record_request_stall_progress(
        &mut self,
        turn_id: &str,
        results: &[&ActionResult],
    ) {
        if results.is_empty() || self.agent.request_waits.recipients.is_empty() {
            return;
        }
        let Some(turn) = self
            .agent_turn_ledger()
            .turn(turn_id)
            .filter(|turn| {
                self.agent_shell_store()
                    .get(&turn.pane_id)
                    .is_some_and(|shell| shell.session_id == turn.conversation_id)
            })
            .cloned()
        else {
            return;
        };
        let results: Vec<_> = results
            .iter()
            .filter_map(|result| progress_digest(result))
            .collect();
        if results.is_empty() {
            return;
        }
        let incarnation = self
            .agent_shell_store()
            .get(&turn.pane_id)
            .map(|shell| shell.native_message_incarnation.clone());
        let now_ms = super::super::current_unix_millis();
        let messages = self.control.message_service();
        let waits = &mut self.agent.request_waits;
        let mut changed = false;
        let mut cycle_owner = false;
        for (generation, slots) in &mut waits.recipients {
            let Some(receipt) = waits.requests.receipt(*generation) else {
                continue;
            };
            for (recipient, slot) in receipt.proof().recipients().zip(slots) {
                if recipient.as_str() != turn.agent_id
                    || slot.outcome.is_some()
                    || !messages.acceptance_recipient_is_current(receipt.proof(), recipient)
                {
                    continue;
                }
                let matches_turn = |task: &TaskAttempt| {
                    task.turn == turn.turn_id
                        && task.conversation == turn.conversation_id
                        && task.started == turn.started_at_unix_seconds
                };
                let stall_owner = slot.task.as_ref().is_some_and(matches_turn);
                cycle_owner |= slot.delivered_to.as_ref().is_some_and(|delivery| {
                    matches_turn(&delivery.attempt)
                        && incarnation.as_ref() == Some(&delivery.incarnation)
                });
                if !stall_owner {
                    continue;
                }
                for digest in &results {
                    if slot.stall_progress.contains(digest) {
                        continue;
                    }
                    if slot.stall_progress.len() == RECENT_PROGRESS {
                        slot.stall_progress.remove(0);
                    }
                    slot.stall_progress.push(*digest);
                    slot.stall_progress_at_ms = slot.stall_progress_at_ms.max(now_ms);
                    slot.stall_delay = DelayReceipt::Unchecked;
                    changed = true;
                }
            }
        }
        if cycle_owner
            && waits.cycles.record_output(turn_id, &results)
            && self.request_cycle_successor(turn_id).is_some()
        {
            self.note_request_cycle_topology_change();
        }
        if changed {
            self.note_request_stall_settlement();
        }
    }

    /// Identifies the exact still-parked wait without treating holds as absent
    /// dependencies. This is graph membership, never provider admission.
    pub(super) fn parked_explicit_wait(
        &self,
        turn: &AgentTurnRecord,
        edge: &Edge,
    ) -> Option<&ActionResult> {
        if turn.state != AgentTurnState::Blocked
            || turn.started_at_unix_seconds != edge.started
            || self
                .agent
                .agent_scheduler
                .waiting_turn(&turn.turn_id)
                .is_none_or(|work| work.conversation_id != turn.conversation_id)
            || self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_none_or(|shell| shell.session_id != turn.conversation_id)
        {
            return None;
        }
        let execution = self.agent_turn_executions().get(&turn.turn_id)?;
        let batch = execution.response.action_batch.as_ref()?;
        if !batch.actions.iter().any(|action| {
            action.id == edge.wait_action_id
                && matches!(
                    action.payload,
                    AgentActionPayload::Wait {
                        for_message: Some(_),
                        ..
                    }
                )
        }) {
            return None;
        }
        execution.action_results.iter().find(|result| {
            result.action_id == edge.wait_action_id
                && result.action_type == "wait"
                && result.status == ActionStatus::Running
        })
    }

    /// Holds on the original turn that bar a non-authoritative continuation.
    pub(super) fn explicit_wait_wake_is_eligible(
        &self,
        turn: &AgentTurnRecord,
        edge: &Edge,
    ) -> bool {
        self.session.lifecycle_state() == crate::runtime::RuntimeLifecycleState::Running
            && !self.message_restore_pending()
            && !self.completion_admission_is_inhibited()
            && !self.completion_finalization_holds_new_work()
            && !self.agent_turn_is_human_paused(&turn.turn_id)
            && !self.budget_activity_inhibits_turn(&turn.turn_id)
            && !self.agent_turn_has_blocked_approval(&turn.turn_id)
            && !self.agent_turn_has_issued_work(&turn.turn_id)
            && !self.parent_has_pending_joined_tasks(&turn.turn_id)
            && !self.message_completion_pending(&turn.turn_id)
            && !self.agent_provider_failure_is_refused(&turn.turn_id)
            && !self.provider_offer_has_completion_progress_owner(&turn.turn_id)
            && !self.persistence.bookkeeping_pending_at(
                &turn.conversation_id,
                self.agent_turn_transcript_store(&turn.turn_id).as_ref(),
            )
            && !self.canonical_message_pending_for_conversation(&turn.conversation_id)
            && !self.owned_child_completion_context_pending(turn)
            && self
                .ensure_completion_required_gates_ready(&turn.turn_id)
                .is_ok()
            && self
                .agent_turn_executions()
                .get(&turn.turn_id)
                .is_some_and(|execution| {
                    execution.action_results.iter().all(|result| {
                        result.status == ActionStatus::Succeeded
                            || result.action_id == edge.wait_action_id
                    })
                })
    }

    /// Selects a parked wait that can spend its independent stall allowance.
    fn parked_stall_wait(&self, turn: &AgentTurnRecord, edge: &Edge) -> Option<&ActionResult> {
        let result = self.parked_explicit_wait(turn, edge)?;
        let slot = self
            .agent
            .request_waits
            .recipients
            .get(&edge.generation)?
            .get(edge.recipient)?;
        (slot.outcome.is_none()
            && slot.stall_delay != DelayReceipt::Offered
            && self.explicit_wait_wake_is_eligible(turn, edge))
        .then_some(result)
    }

    /// Determines whether this edge is eligible for the delay decision. For
    /// nonowned peers only coarse local liveness is used, not task identity or
    /// output. A later task cannot extend a captured owned attempt.
    fn stall_wait_candidate(
        &self,
        turn: &AgentTurnRecord,
        edge: &Edge,
        now_ms: u64,
    ) -> Option<&ActionResult> {
        let result = self.parked_stall_wait(turn, edge)?;
        let receipt = self.agent.request_waits.requests.receipt(edge.generation)?;
        let recipient = receipt.proof().recipients().nth(edge.recipient)?;
        let messages = self.control.message_service();
        if receipt.origin().agent_id.as_str() != turn.agent_id
            || receipt.origin().conversation_id != turn.conversation_id
            || !messages.acceptance_sender_is_current(receipt.proof())
            || !messages.acceptance_recipient_is_current(receipt.proof(), recipient)
            || self.request_wait_context_pending_for_turn_at(turn, now_ms)
        {
            return None;
        }
        let task = self
            .agent
            .request_waits
            .recipients
            .get(&edge.generation)?
            .get(edge.recipient)?
            .task
            .as_ref();
        let working = match task {
            Some(task) => self
                .agent_turn_ledger()
                .turn(&task.turn)
                .is_some_and(|child| {
                    child.conversation_id == task.conversation
                        && child.started_at_unix_seconds == task.started
                        && self
                            .agent_shell_store()
                            .get(&child.pane_id)
                            .is_some_and(|shell| shell.session_id == task.conversation)
                        && self.stall_peer_has_work(child)
                }),
            None => self
                .runtime_agent_active_turn(recipient.as_str())
                .is_some_and(|peer| self.stall_peer_has_work(&peer)),
        };
        (!working).then_some(result)
    }

    /// Only exposes a yes/no scheduling or settlement obligation to the caller.
    /// A fair reacquisition can still have a Blocked ledger row; an ordinary
    /// peer wait without any independent obligation is not itself live work.
    fn stall_peer_has_work(&self, peer: &AgentTurnRecord) -> bool {
        let id = &peer.turn_id;
        matches!(peer.state, AgentTurnState::Queued | AgentTurnState::Running)
            || self
                .agent
                .agent_scheduler
                .reacquiring_turns()
                .any(|work| work.turn_id == *id && work.conversation_id == peer.conversation_id)
            || self.agent_turn_has_issued_work(id)
            || self.agent_turn_has_blocked_approval(id)
            || self.agent_turn_is_human_paused(id)
            || self.budget_activity_inhibits_turn(id)
            || self.parent_has_pending_joined_tasks(id)
            || self.message_completion_pending(id)
            || self.provider_offer_has_completion_progress_owner(id)
            || self.persistence.bookkeeping_pending_at(
                &peer.conversation_id,
                self.agent_turn_transcript_store(id).as_ref(),
            )
            || self.canonical_message_pending_for_conversation(&peer.conversation_id)
            || self.ensure_completion_required_gates_ready(id).is_err()
    }

    /// Finds an unspent parked edge without inspecting any recipient work.
    /// Only the bounded due sweep performs the authoritative eligibility check.
    pub(crate) fn has_request_stall_recheck(&self) -> bool {
        let waits = &self.agent.request_waits;
        waits.edges.iter().any(|(id, edge)| {
            waits.stall_deadline(edge).is_some()
                && self.agent_turn_ledger().turn(id).is_some_and(|turn| {
                    turn.state == AgentTurnState::Blocked
                        && turn.started_at_unix_seconds == edge.started
                })
        })
    }

    /// Evaluates a bounded cohort only after ordinary delivery has reconciled
    /// replies and lifecycle evidence. No new turn, send, or task is issued.
    pub(in crate::runtime::agent) fn reassess_stalled_requests(
        &mut self,
        now_ms: u64,
    ) -> Result<bool> {
        use std::ops::Bound::{Excluded, Unbounded};

        let waits = &self.agent.request_waits;
        let after = waits.stall_sweep_after.as_ref();
        let tail = after.map_or(Unbounded, Excluded);
        let due: Vec<_> = waits
            .edges
            .range::<String, _>((tail, Unbounded))
            .chain(
                after
                    .into_iter()
                    .flat_map(|id| waits.edges.range::<String, _>(..=id)),
            )
            .filter(|(_, edge)| waits.stall_deadline(edge).is_some_and(|due| now_ms >= due))
            .take(MAX_DUE_PER_SWEEP)
            .map(|(id, edge)| (id.clone(), edge.clone()))
            .collect();
        let mut changed = false;
        for (id, edge) in due {
            self.agent.request_waits.stall_sweep_after = Some(id.clone());
            let candidate = self
                .agent_turn_ledger()
                .turn(&id)
                .cloned()
                .and_then(|turn| {
                    let result = self.stall_wait_candidate(&turn, &edge, now_ms)?.clone();
                    let anchor = self.agent.request_waits.anchors.get(&edge.generation)?;
                    self.request_parent_anchor_is_current(&turn, anchor)
                        .then_some((turn, result))
                });
            let Some((turn, mut result)) = candidate else {
                let waits = &mut self.agent.request_waits;
                if let Some(edge) = waits.edges.get_mut(&id) {
                    edge.stall_deferred_epoch = Some(waits.stall_settlement_epoch);
                }
                continue;
            };
            // Retain the decision even if the queue or context is unavailable.
            // Publish to chronology only once admission can proceed, so a real
            // outcome can still take precedence while this receipt is pending.
            let slot = &mut self
                .agent
                .request_waits
                .recipients
                .get_mut(&edge.generation)
                .expect("validated original request")[edge.recipient];
            if slot.stall_delay == DelayReceipt::Unchecked {
                slot.stall_delay = DelayReceipt::Pending;
            }
            let mut scheduler = self.agent.agent_scheduler.clone();
            match scheduler.requeue_waiting(&turn.turn_id) {
                Ok(_) => {}
                Err(error) if error.kind() == mez_agent::SchedulerErrorKind::QueueFull => continue,
                Err(error) => return Err(error.into()),
            }
            result.status = ActionStatus::Succeeded;
            result.content = vec![mez_agent::ActionContentBlock::text(
                "The requested answer is delayed or unknown. Reassess or continue authorized independent work; do not automatically resend or replay work.",
            )];
            result.structured_content_json = Some(
                serde_json::json!({
                    "state": "answer_delayed", "dependency_generation": edge.generation,
                    "dependency_satisfied": false, "progress_witness": false,
                })
                .to_string(),
            );
            if let Err(error) = self.append_action_result_context_if_absent(&turn.turn_id, &result)
            {
                let slot = &mut self
                    .agent
                    .request_waits
                    .recipients
                    .get_mut(&edge.generation)
                    .expect("validated original request")[edge.recipient];
                if slot.stall_delay != DelayReceipt::ContextRefused {
                    eprintln!(
                        "mez: retained stalled wait receipt could not enter context: {error}"
                    );
                    slot.stall_delay = DelayReceipt::ContextRefused;
                }
                continue;
            }
            self.agent.agent_scheduler = scheduler;
            let execution = self
                .agent_turn_executions_mut()
                .get_mut(&turn.turn_id)
                .expect("validated parked execution");
            let wait = execution
                .action_results
                .iter_mut()
                .find(|wait| wait.action_id == result.action_id)
                .expect("validated parked wait");
            *wait = result;
            execution.final_turn = false;
            execution.terminal_state = super::super::runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                false,
            );
            self.agent
                .request_waits
                .recipients
                .get_mut(&edge.generation)
                .expect("validated original request")[edge.recipient]
                .stall_delay = DelayReceipt::Offered;
            changed = true;
        }
        if changed {
            self.note_request_cycle_topology_change();
            self.start_ready_agent_turns()?;
        }
        Ok(changed)
    }
}

impl RuntimeRequestWaits {
    /// Returns the earliest eligible check using only reserved edge metadata.
    fn stall_deadline(&self, edge: &Edge) -> Option<u64> {
        let parked_at = edge.stall_parked_at_ms?;
        let slot = self.recipients.get(&edge.generation)?.get(edge.recipient)?;
        if edge.stall_deferred_epoch == Some(self.stall_settlement_epoch)
            || slot.outcome.is_some()
            || slot.stall_delay == DelayReceipt::Offered
        {
            return None;
        }
        Some(
            parked_at
                .max(slot.stall_progress_at_ms)
                .saturating_add(REASSESS_AFTER_MS),
        )
    }
}

/// Uses only known result payloads, not action summaries or freshness skips.
/// Unknown result shapes conservatively do not rearm the wait.
fn progress_digest(result: &ActionResult) -> Option<[u8; 32]> {
    use serde_json::Value;

    if result.status != ActionStatus::Succeeded || result.is_error {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(result.action_type.as_bytes());
    let data: Value = serde_json::from_str(result.structured_content_json.as_deref()?).ok()?;
    let mut nonempty = false;
    let mut add = |text: &str| {
        if !text.trim().is_empty() {
            nonempty = true;
            digest.update((text.len() as u64).to_le_bytes());
            digest.update(text.as_bytes());
        }
    };
    match result.action_type {
        "shell_command" => {
            let observation = data.get("terminal_observation")?;
            if observation["transport_incomplete"].as_bool() == Some(true) {
                return None;
            }
            add(observation["combined_output_preview"].as_str()?);
        }
        "issue_query" => {
            for issue in data["issues"].as_array()? {
                add(&issue_evidence(issue));
            }
        }
        "issue_add" => add(&issue_evidence(&data)),
        "issue_update" if data["updated"].as_bool() == Some(true) => {
            add(&issue_evidence(&data["record"]));
        }
        "issue_delete" if data["deleted"].as_bool() == Some(true) => {
            add(data["id"].as_str()?);
        }
        "memory_search" => {
            for record in data["results"].as_array()? {
                if let Some(content) = record["content"].as_str() {
                    add(content);
                }
            }
        }
        "fetch_url" => add(&result.content.first()?.text),
        "web_search" => {
            let observation = data.get("terminal_observation")?;
            if observation["returned_results"].as_u64()? == 0 {
                return None;
            }
            let text = &result.content.first()?.text;
            add(text
                .strip_suffix("\n[mez: recency filtering is best-effort for this backend]")
                .unwrap_or(text));
        }
        "mcp_call" if data["is_error"].as_bool() == Some(false) => {
            for item in data["content"].as_array()? {
                match item["type"].as_str() {
                    Some("text") => {
                        if let Some(text) =
                            item["text"].as_str().filter(|text| !text.trim().is_empty())
                        {
                            add(&serde_json::json!(["text", text]).to_string());
                        }
                    }
                    Some("image" | "audio") => {
                        if let Some(body) =
                            item["data"].as_str().filter(|body| !body.trim().is_empty())
                        {
                            add(&serde_json::json!([item["type"], item["mimeType"], body])
                                .to_string());
                        }
                    }
                    _ => {}
                }
            }
            let mut structured = data["structured_content"].clone();
            if structured
                .as_object()
                .is_some_and(|object| !object.is_empty())
            {
                // serde_json preserves insertion order in this workspace.
                structured.sort_all_objects();
                add(&serde_json::json!(["structured_content", structured]).to_string());
            }
        }
        "apply_patch" if data["effect_certainty"].as_str() == Some("confirmed") => {
            for endpoint in data["confirmed_endpoints"].as_array()? {
                if let Some(diff) = endpoint["diff"].as_str() {
                    add(diff);
                }
            }
        }
        _ => return None,
    }
    nonempty.then(|| digest.finalize().into())
}

/// Keeps issue content and stable record identity, excluding timestamps and
/// query/admission metadata. A missing record is not a result.
fn issue_evidence(record: &serde_json::Value) -> String {
    if record["title"]
        .as_str()
        .is_none_or(|title| title.trim().is_empty())
    {
        return String::new();
    }
    serde_json::json!([
        record["id"],
        record["kind"],
        record["state"],
        record["priority"],
        record["title"],
        record["body"],
        record["notes"],
        record["depends_on"]
    ])
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mez_agent::{
        AgentAction, AgentTurnTrigger,
        mcp::{McpExecutionRequest, McpExecutionResponse},
    };

    /// Uses the actual MCP conversion boundary: display fallback text is not
    /// progress, but changed structured evidence with identical display text is.
    #[test]
    fn request_bound_stall_mcp_progress_uses_payload_not_display_fallback() {
        let turn = AgentTurnRecord {
            turn_id: "turn-mcp".into(),
            conversation_id: "conversation-mcp".into(),
            agent_id: "agent-mcp".into(),
            pane_id: "%1".into(),
            trigger: AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 1,
            deadline_at_unix_millis: 0,
            policy_profile: "default".into(),
            model_profile: "default".into(),
            parent_turn_id: None,
            state: AgentTurnState::Running,
            cooperation_mode: None,
            initial_capability: None,
        };
        let request = McpExecutionRequest {
            server_id: "fixture".into(),
            tool_name: "read".into(),
            arguments_json: "{}".into(),
            timeout_ms: 1_000,
            schema_generation: "fixture-schema".into(),
        };
        let convert = |id: &str, content: &str, structured: Option<&str>, is_error| {
            let action = AgentAction {
                id: id.into(),
                payload: AgentActionPayload::McpCall {
                    server: request.server_id.clone(),
                    tool: request.tool_name.clone(),
                    arguments_json: request.arguments_json.clone(),
                },
            };
            mez_agent::mcp_response_to_action_result(
                &turn,
                &action,
                &request,
                McpExecutionResponse {
                    content_json: content.into(),
                    structured_content_json: structured.map(str::to_owned),
                    is_error,
                },
            )
            .unwrap()
        };
        let empty = convert("empty", "[]", None, false);
        assert_eq!(empty.content_text(), "[]");
        assert_eq!(progress_digest(&empty), None);
        assert_eq!(
            progress_digest(&convert(
                "blank",
                r#"[{"type":"text","text":" "}]"#,
                Some("{}"),
                false
            )),
            None
        );
        let initial = convert(
            "first",
            "[]",
            Some(r#"{"records":1,"state":"ready"}"#),
            false,
        );
        let duplicate = convert(
            "second",
            "[]",
            Some(r#"{"state":"ready","records":1}"#),
            false,
        );
        let changed = convert(
            "third",
            "[]",
            Some(r#"{"records":2,"state":"ready"}"#),
            false,
        );
        assert_eq!(initial.content, changed.content);
        let digest = progress_digest(&initial).expect("nonempty structured evidence");
        assert_eq!(progress_digest(&duplicate), Some(digest));
        assert_ne!(progress_digest(&changed).unwrap(), digest);
        assert_eq!(
            progress_digest(&convert("error", "[]", Some(r#"{"records":2}"#), true)),
            None
        );
    }
}
