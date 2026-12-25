//! Runtime agent local issue action helpers.
//!
//! This module owns provider-produced `issue_add`, `issue_update`,
//! `issue_query`, and `issue_delete` execution after the issues capability
//! exposes those actions.
//! It keeps project resolution and SQLite persistence behind the runtime
//! service so provider turns receive compact structured action results.

use super::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution,
    AgentTurnRecord, AgentTurnState, BTreeMap, MezError, PathBuf, Result, RuntimeSessionService,
    current_unix_seconds, runtime_agent_action_summary,
    runtime_agent_turn_state_from_action_results, runtime_mezzanine_error_code,
};
use crate::runtime::runtime_effective_config_value;
use crate::storage::issues::IssueWriteError;
use mez_agent::issues::{
    issue_delete_action_result, issue_query_action_result, issue_query_freshness_key,
    issue_query_freshness_skip_action_result, issue_record_action_result,
    issue_update_action_result,
};
use std::path::Path;

impl RuntimeSessionService {
    /// Publish the skipped issue disposition at the pre-dispatch boundary.
    /// Keep the temporary execution off the async continuation's stored frame.
    pub(super) fn publish_skipped_issue_actions(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<()> {
        if execution.terminal_state == AgentTurnState::Failed {
            let mut proposed = execution.clone();
            if self.settle_skipped_issue_actions(turn, &mut proposed) {
                self.adopt_completion_canonical_transition(turn, execution, &proposed)?;
                *execution = proposed;
            }
        }
        Ok(())
    }

    /// The issue executor is being bypassed after a correctable batch failure.
    /// Call only before offering issue work (or starting the inline executor).
    /// A live reservation or retained original worker prevents this path from
    /// asserting that an action did not start, even after owner retirement.
    pub(super) fn settle_skipped_issue_actions(
        &self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> bool {
        if execution.terminal_state != AgentTurnState::Failed
            || self
                .agent
                .pending_agent_provider_persistence
                .contains(&turn.turn_id)
            || self
                .agent
                .persistence_custody
                .has_unwithdrawn_phase(&turn.turn_id)
            || !execution
                .action_results
                .iter()
                .any(super::runtime_action_result_is_feedback_candidate)
        {
            return false;
        }
        let mut changed = false;
        for result in &mut execution.action_results {
            if result.status == ActionStatus::Running
                && !result.is_error
                && matches!(
                    result.action_type,
                    "issue_add" | "issue_update" | "issue_query" | "issue_delete"
                )
            {
                *result = Self::unstarted_sibling_result(result);
                changed = true;
            }
        }
        changed
    }

    /// Executes provider-produced issue actions for one running turn.
    pub(crate) fn execute_running_issue_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Running
            && !self.search_local_suffix_owns_capacity(turn, execution)
        {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut executed = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || !matches!(
                    execution.action_results[index].action_type,
                    "issue_add" | "issue_update" | "issue_query" | "issue_delete"
                )
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running issue result does not match an action")
                })?;
            if !self.queue_ordered_provider_header(&turn.pane_id, execution, &action)? {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: {}",
                        runtime_agent_action_summary(&action)
                            .unwrap_or_else(|| "issue action".to_string())
                    ),
                )?;
            }
            execution.action_results[index] = self.execute_issue_action_for_turn(turn, &action)?;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            executed = executed.saturating_add(1);
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        Ok(executed)
    }

    fn execute_issue_action_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
    ) -> Result<ActionResult> {
        let enabled = runtime_issues_enabled(self);
        let config_root = self
            .integration
            .config_root()
            .map(|path| path.to_path_buf());
        let store = config_root.as_ref().map(|config_root| {
            crate::storage::issues::IssueStore::from_database_path(runtime_issue_database_path(
                self,
                config_root,
            ))
        });
        let project = config_root
            .as_ref()
            .map(|config_root| issue_action_project(self, turn, config_root))
            .unwrap_or_default();
        let mut freshness = self
            .agent
            .agent_turn_issue_query_freshness
            .remove(&turn.turn_id)
            .unwrap_or_default();
        let (result, records_changed) = execute_issue_action_with_context(
            turn,
            action,
            enabled,
            store.as_ref(),
            &project,
            &mut freshness,
        )?;
        if !freshness.is_empty() {
            self.agent
                .agent_turn_issue_query_freshness
                .insert(turn.turn_id.clone(), freshness);
        }
        if records_changed {
            self.invalidate_agent_prompt_selector_extra_candidates();
        }
        Ok(result)
    }
}

/// Executes one issue action from immutable worker context.
pub(crate) fn execute_issue_action_with_context(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    enabled: bool,
    store: Option<&crate::storage::issues::IssueStore>,
    project: &str,
    freshness: &mut BTreeMap<String, String>,
) -> Result<(ActionResult, bool)> {
    if !enabled {
        return Ok((
            ActionResult::failed(
                turn,
                action,
                ActionStatus::Failed,
                "issues_disabled",
                "issue actions require issues.enabled to be true".to_string(),
            )?,
            false,
        ));
    }
    let Some(store) = store else {
        return Ok((
            ActionResult::failed(
                turn,
                action,
                ActionStatus::Failed,
                "issue_store_unavailable",
                "issue actions require a configured config root".to_string(),
            )?,
            false,
        ));
    };
    match &action.payload {
        AgentActionPayload::IssueAdd {
            kind,
            state,
            priority,
            title,
            body,
            notes,
            depends_on,
        } => {
            let result = store.add_issue_with_dependencies(
                mez_agent::issues::NewIssueRecord {
                    project: project.to_string(),
                    kind: mez_agent::issues::IssueKind::parse(kind)?,
                    state: state
                        .as_deref()
                        .map(mez_agent::issues::IssueState::parse)
                        .transpose()?,
                    priority: priority
                        .and_then(|value| u8::try_from(value).ok())
                        .unwrap_or(mez_agent::issues::DEFAULT_ISSUE_PRIORITY),
                    title: title.clone(),
                    body: body.clone(),
                    notes: notes.clone(),
                    depends_on: depends_on.clone(),
                },
                current_unix_seconds(),
            );
            match result {
                Ok(record) => {
                    freshness.clear();
                    Ok((
                        issue_record_action_result(turn, action, "added", &record),
                        true,
                    ))
                }
                Err(error) => Ok((
                    issue_action_failure_result(turn, action, "add", None, depends_on, error)?,
                    false,
                )),
            }
        }
        AgentActionPayload::IssueUpdate {
            id,
            kind,
            state,
            priority,
            title,
            body,
            clear_body,
            notes,
            clear_notes,
            depends_on,
            clear_depends_on,
        } => {
            let result = store.update_issue(
                project.to_string(),
                id.clone(),
                mez_agent::issues::IssueUpdate {
                    kind: kind
                        .as_deref()
                        .map(mez_agent::issues::IssueKind::parse)
                        .transpose()?,
                    state: state
                        .as_deref()
                        .map(mez_agent::issues::IssueState::parse)
                        .transpose()?,
                    priority: priority.and_then(|value| u8::try_from(value).ok()),
                    title: title.clone(),
                    body: body.clone(),
                    clear_body: *clear_body,
                    notes: notes.clone(),
                    clear_notes: *clear_notes,
                    depends_on: depends_on.clone(),
                    clear_depends_on: *clear_depends_on,
                },
                current_unix_seconds(),
            );
            match result {
                Ok(result) => {
                    if result.updated {
                        freshness.clear();
                    }
                    let updated = result.updated;
                    Ok((issue_update_action_result(turn, action, &result), updated))
                }
                Err(error) => Ok((
                    issue_action_failure_result(
                        turn,
                        action,
                        "update",
                        Some(id),
                        depends_on.as_deref().unwrap_or_default(),
                        error,
                    )?,
                    false,
                )),
            }
        }
        AgentActionPayload::IssueQuery {
            kind,
            state,
            text,
            limit,
            refresh,
        } => {
            let kind = kind
                .as_deref()
                .map(mez_agent::issues::IssueKind::parse)
                .transpose()?;
            let state = match state.as_deref() {
                Some("all") => None,
                Some(state) => Some(mez_agent::issues::IssueState::parse(state)?),
                None => Some(mez_agent::issues::IssueState::Open),
            };
            let limit = limit.and_then(|value| usize::try_from(value).ok());
            let query = mez_agent::issues::IssueQuery::new_with_state(
                project.to_string(),
                kind,
                state,
                text.clone(),
                limit,
            )?;
            let freshness_key = issue_query_freshness_key(&query);
            if !*refresh && let Some(reused_action_id) = freshness.get(&freshness_key) {
                return Ok((
                    issue_query_freshness_skip_action_result(
                        turn,
                        action,
                        &query,
                        reused_action_id,
                    ),
                    false,
                ));
            }
            match store.query_issues(&query) {
                Ok(records) => {
                    let result = issue_query_action_result(turn, action, &query, &records);
                    freshness.insert(freshness_key, action.id.clone());
                    Ok((result, false))
                }
                Err(error) => Ok((
                    ActionResult::failed(
                        turn,
                        action,
                        ActionStatus::Failed,
                        runtime_mezzanine_error_code(error.kind()),
                        error.message().to_string(),
                    )?,
                    false,
                )),
            }
        }
        AgentActionPayload::IssueDelete { id } => {
            match store.delete_issue(project.to_string(), id.clone()) {
                Ok(result) => {
                    if result.deleted {
                        freshness.clear();
                    }
                    let deleted = result.deleted;
                    Ok((issue_delete_action_result(turn, action, &result), deleted))
                }
                Err(error) => Ok((
                    ActionResult::failed(
                        turn,
                        action,
                        ActionStatus::Failed,
                        runtime_mezzanine_error_code(error.kind()),
                        error.message().to_string(),
                    )?,
                    false,
                )),
            }
        }
        _ => Err(MezError::invalid_args(
            "issue execution requires an issue action",
        )),
    }
}

/// Builds one issue failure, attaching actionable dependency correction data when applicable.
fn issue_action_failure_result(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    operation: &str,
    issue_id: Option<&String>,
    dependency_ids: &[String],
    rejection: IssueWriteError,
) -> Result<ActionResult> {
    let (error, blocking_issue_ids) = rejection.into_error_and_blockers();
    let message = error.message();
    let dependency_failure = error.kind() == crate::error::MezErrorKind::InvalidArgs
        && (message.starts_with("issue dependency ")
            || message.starts_with("issue dependencies ")
            || message == "issue cannot depend on itself");
    let mut result = ActionResult::failed(
        turn,
        action,
        ActionStatus::Failed,
        runtime_mezzanine_error_code(error.kind()),
        message.to_string(),
    )?;
    let details = if let Some(blocking_issue_ids) = blocking_issue_ids {
        let retry_guidance = if operation == "update" {
            "inspect the blocking issues; if appropriate, submit a notes-only update without changing state or dependencies"
        } else {
            "inspect the blocking issues before requesting creation in the resolved state"
        };
        Some(serde_json::json!({
            "state": "issue_dependency_validation_failed",
            "operation": operation,
            "issue_id": issue_id,
            "dependency_ids": dependency_ids,
            "blocking_issue_ids": blocking_issue_ids,
            "reason": "unresolved_prerequisites",
            "mutation_applied": false,
            "retry_guidance": retry_guidance,
        }))
    } else if dependency_failure {
        let missing_dependency_id = message
            .strip_prefix("issue dependency `")
            .and_then(|message| message.split_once('`').map(|(id, _)| id));
        let reason = if missing_dependency_id.is_some() {
            "missing_dependency"
        } else if message.contains("cycle") {
            "dependency_cycle"
        } else if message.contains("itself") {
            "self_dependency"
        } else if message.contains("duplicates") {
            "duplicate_dependency"
        } else {
            "invalid_dependency"
        };
        Some(serde_json::json!({
            "state": "issue_dependency_validation_failed",
            "operation": operation,
            "issue_id": issue_id,
            "dependency_ids": dependency_ids,
            "missing_dependency_id": missing_dependency_id,
            "reason": reason,
            "mutation_applied": false,
            "retry_guidance": "query or validate the referenced issue ids, correct depends_on, and retry; if the prior result was ambiguous, query for the same title before retrying",
        }))
    } else {
        None
    };
    if let Some(details) = details {
        let details = details.to_string();
        result.structured_content_json = Some(details.clone());
        if let Some(action_error) = result.error.as_mut() {
            action_error.data_json = Some(details);
        }
    }
    Ok(result)
}

pub(super) fn runtime_issues_enabled(service: &RuntimeSessionService) -> bool {
    runtime_effective_config_value(service.integration.config_layers())
        .ok()
        .and_then(|root| {
            root.get("issues")
                .and_then(|issues| issues.get("enabled"))
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(true)
}

pub(crate) fn runtime_issue_database_path(
    service: &RuntimeSessionService,
    config_root: &PathBuf,
) -> crate::storage::issues::IssueDatabasePath {
    let configured = runtime_effective_config_value(service.integration.config_layers())
        .ok()
        .and_then(|root| {
            root.get("issues")
                .and_then(|issues| issues.get("database_path"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    crate::storage::issues::issue_database_location(config_root, configured.as_deref())
}

pub(crate) fn issue_action_project(
    service: &RuntimeSessionService,
    turn: &AgentTurnRecord,
    config_root: &Path,
) -> String {
    service
        .agent_effective_working_directory(&turn.pane_id)
        .unwrap_or_else(|| config_root.to_path_buf())
        .pipe(crate::storage::issues::project_key_for_working_directory)
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}

impl<T> Pipe for T {}
