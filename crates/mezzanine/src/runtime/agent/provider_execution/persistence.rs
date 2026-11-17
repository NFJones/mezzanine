//! Blocking provider-settlement persistence work.
//!
//! The serialized runtime actor validates provider completions and prepares
//! immutable repository/action context. This module prepares checked fork history
//! or performs SQLite-backed memory and issue actions in separate phases,
//! preserving family ordering before returning typed
//! results for actor-owned audit, presentation, scheduler, and continuation
//! application. The complete captured action identity frame is checked before
//! any memory/issue effects. This structural check is not budget admission,
//! argument validation, or permission to replay an issued action. Returned
//! executor errors retain preceding results and the original error; later
//! candidates remain unissued. Panic/cancellation custody is not provided here.

use super::super::{
    ActionStatus, AgentActionPayload, AgentTurnState, MezError, Result,
    runtime_agent_turn_state_from_action_results,
};
use crate::runtime::{RuntimeAgentProviderPersistenceOutcome, RuntimeAgentProviderPersistenceWork};

/// Reads actor-captured fork history or settles memory and issue actions on a worker.
pub(crate) fn execute_agent_provider_persistence_work(
    work: RuntimeAgentProviderPersistenceWork,
) -> Result<RuntimeAgentProviderPersistenceOutcome> {
    let RuntimeAgentProviderPersistenceWork {
        issuance,
        turn,
        generation,
        model_profile,
        provider_id,
        execution,
        fork_read,
        bookkeeping_read,
        memory_enabled,
        memory_store,
        memory_scopes,
        memory_default_ttl_days,
        issues_enabled,
        issue_store,
        issue_project,
        mut issue_query_freshness,
        actions_executed_before_persistence,
        settled_action_results_before_persistence,
    } = work;
    // Duplicate delivery is not failure of the genuine worker. Do not validate,
    // read, write, or emit an error that could consume its still-live generation.
    if !issuance.claim() {
        let withdrawn_delivery = issuance.withdrawn();
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            duplicate_delivery: !withdrawn_delivery,
            withdrawn_delivery,
            execution_failure: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: None,
            fork_snapshot: None,
            bookkeeping_read: None,
            bookkeeping_history: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    }
    if let Some(read) = fork_read {
        #[cfg(test)]
        read.signal_worker_started();
        let snapshot = read.execute().map_err(|error| error.message().to_string());
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            duplicate_delivery: false,
            withdrawn_delivery: false,
            execution_failure: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: Some(read),
            fork_snapshot: Some(snapshot),
            bookkeeping_read: None,
            bookkeeping_history: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    }
    if let Some(read) = bookkeeping_read {
        let history = read.execute()?;
        let sequence = read.next_sequence()?;
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            duplicate_delivery: false,
            withdrawn_delivery: false,
            execution_failure: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: None,
            fork_snapshot: None,
            bookkeeping_read: Some(read),
            bookkeeping_history: Some((history, sequence)),
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    }
    let Some(batch) = execution.response.action_batch.as_ref() else {
        if !execution.action_results.is_empty() {
            return Err(MezError::invalid_state(
                "provider persistence results have no captured action batch",
            ));
        }
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            duplicate_delivery: false,
            withdrawn_delivery: false,
            execution_failure: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: None,
            fork_snapshot: None,
            bookkeeping_read: None,
            bookkeeping_history: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    };

    // A late missing/aliased/foreign result must not turn an earlier committed
    // action into an error with no returned result. Qualify the entire captured
    // frame before either family; later execution still uses original indexes.
    if execution.request.turn_id != turn.turn_id || execution.request.agent_id != turn.agent_id {
        return Err(MezError::invalid_state(
            "provider persistence execution owner does not match captured turn",
        ));
    }
    let mut actions = std::collections::BTreeMap::new();
    for action in &batch.actions {
        if action.id.is_empty() || actions.insert(action.id.as_str(), action).is_some() {
            return Err(MezError::invalid_state(
                "provider persistence action identity is empty or duplicated",
            ));
        }
    }
    let mut result_ids = std::collections::BTreeSet::new();
    for pending in &execution.action_results {
        let action = actions.get(pending.action_id.as_str()).ok_or_else(|| {
            MezError::invalid_state("provider persistence result does not match an action")
        })?;
        if pending.turn_id != turn.turn_id
            || pending.agent_id != turn.agent_id
            || pending.action_type != action.action_type()
            || !result_ids.insert(pending.action_id.as_str())
        {
            return Err(MezError::invalid_state(
                "provider persistence result identity does not match captured action",
            ));
        }
    }
    if result_ids.len() != actions.len() {
        return Err(MezError::invalid_state(
            "provider persistence action is missing its captured result",
        ));
    }

    let mut projected_results = execution.action_results.clone();
    let mut memory_results = Vec::new();
    let mut issue_results = Vec::new();
    let mut issue_records_changed = false;
    let mut result_index = 0;
    // Keep the partial outcome outside the fallible suffix. A returned error
    // is not proof the failing executor had no effects, and never grants replay.
    let executed = (|| -> Result<()> {
        for (index, pending) in execution.action_results.iter().enumerate() {
            if pending.status != ActionStatus::Running
                || !matches!(pending.action_type, "memory_search" | "memory_store")
            {
                continue;
            }
            result_index = index;
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == pending.action_id)
                .ok_or_else(|| {
                    MezError::invalid_state("running memory result does not match an action")
                })?;
            let result = super::super::memory::execute_memory_action_with_context(
                &turn,
                action,
                memory_enabled,
                memory_store.as_ref(),
                &memory_scopes,
                memory_default_ttl_days,
            )?;
            projected_results[index] = result.clone();
            memory_results.push((index, result));
        }

        let projected_state =
            runtime_agent_turn_state_from_action_results(&projected_results, execution.final_turn);
        if projected_state == AgentTurnState::Running {
            for (index, pending) in execution.action_results.iter().enumerate() {
                if pending.status != ActionStatus::Running
                    || !matches!(
                        pending.action_type,
                        "issue_add" | "issue_update" | "issue_query" | "issue_delete"
                    )
                {
                    continue;
                }
                result_index = index;
                let action = batch
                    .actions
                    .iter()
                    .find(|action| action.id == pending.action_id)
                    .ok_or_else(|| {
                        MezError::invalid_state("running issue result does not match an action")
                    })?;
                if !matches!(
                    action.payload,
                    AgentActionPayload::IssueAdd { .. }
                        | AgentActionPayload::IssueUpdate { .. }
                        | AgentActionPayload::IssueQuery { .. }
                        | AgentActionPayload::IssueDelete { .. }
                ) {
                    return Err(MezError::invalid_state(
                        "running issue result has a non-issue action payload",
                    ));
                }
                let (result, changed) = super::super::issues::execute_issue_action_with_context(
                    &turn,
                    action,
                    issues_enabled,
                    issue_store.as_ref(),
                    &issue_project,
                    &mut issue_query_freshness,
                )?;
                issue_records_changed = issue_records_changed || changed;
                issue_results.push((index, result));
            }
        }
        Ok(())
    })();
    let execution_failure = executed.err().map(|error| {
        crate::runtime::agent_state::RuntimeProviderPersistenceFailure {
            result_index,
            error: std::sync::Arc::new(error),
        }
    });

    Ok(RuntimeAgentProviderPersistenceOutcome {
        duplicate_delivery: false,
        withdrawn_delivery: false,
        execution_failure,
        turn,
        generation,
        model_profile,
        provider_id,
        execution,
        fork_read: None,
        fork_snapshot: None,
        bookkeeping_read: None,
        bookkeeping_history: None,
        memory_results,
        issue_results,
        issue_query_freshness,
        issue_records_changed,
        actions_executed_before_persistence,
        settled_action_results_before_persistence,
    })
}
