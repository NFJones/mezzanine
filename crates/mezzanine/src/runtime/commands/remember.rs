//! Agent memory helper routines for runtime commands.
//!
//! The parent command module owns live command execution. This child module
//! keeps `/remember` model-request shaping, model-output validation, memory
//! record construction, and persistence helpers together so durable-memory
//! command behavior is isolated from unrelated command families.

use super::{
    AgentActionPayload, AgentContext, AgentShellCommandOutcome, ConfigFormat, ConfigMutation,
    ConfigMutationOperation, ConfigMutationValue, ConfigPaths, ConfigScope, ContextSourceKind,
    DEFAULT_PROVIDER_TIMEOUT_MS, MemoryRecord, MemoryScope, MemorySource, MezError,
    ModelInteractionKind, ModelMessage, ModelMessageRole, ModelProfile, ModelRequest,
    ModelResponse, ProviderApiCompatibility, ReqwestProviderHttpTransport, Result,
    RuntimeAgentProviderDispatchProvider, RuntimeAgentRememberDispatch, RuntimeAgentRememberTask,
    RuntimeSessionService, current_unix_seconds,
    deepseek_chat_completions_provider_from_auth_store_with_provider_options,
    discover_project_root, json_escape,
    openai_compatible_provider_from_auth_store_with_provider_options_and_brand,
    openai_responses_provider_from_auth_store_with_provider_options, parse_slash_command,
    resolve_provider_api, runtime_apply_persisted_config_mutation_batch,
    runtime_effective_config_value, runtime_single_mode_arg, runtime_string_array_json,
};
use crate::integrations::agent::provider::anthropic_provider_from_auth_store_with_provider_options;
use crate::runtime::agent_state::RuntimeUncertainRememberWrite;
use crate::runtime::config::runtime_effective_provider_options;
use crate::runtime::{AgentRememberEvent, RenderInvalidationReason, RuntimeTransition};
use crate::security::auth::AuthProfileCredentialSource;
use crate::storage::memory::{MemoryBatchWrite, PersistentMemoryStore};
use mez_agent::memory::{MemoryKind, MemoryState, new_memory_uuid};
use std::{fs, path::PathBuf};

impl RuntimeUncertainRememberWrite {
    /// Reports retained custody without exposing the original memory bodies.
    pub(in crate::runtime) fn refusal_message(&self) -> String {
        let cleanup = self
            .rollback_error
            .as_ref()
            .map_or_else(String::new, |error| {
                format!("; rollback also failed: {}", error.message())
            });
        format!(
            "remember storage outcome uncertain: {}{cleanup}; retained {} records for observation {} in conversation {} ({:?}); inspect stored memories before trying again in a new runtime",
            self.error.message(),
            self.records.len(),
            self.observation_id,
            self.conversation_id,
            self.store,
        )
    }
}

/// Normalized memory candidate returned by the `/remember` model request.
pub(super) struct RuntimeRememberCandidate {
    /// Durable memory taxonomy selected by the model and validated by runtime.
    pub(super) kind: MemoryKind,
    /// Retrieval priority clamped to the persistent-memory valid range.
    priority: u8,
    /// One-line stable summary used for ids and display.
    pub(super) summary: String,
    /// Search/index terms that should appear in stored content.
    keywords: Vec<String>,
    /// Relevance hints that help retrieval choose the record later.
    cues: Vec<String>,
    /// Durable body stored as the main memory content.
    content: String,
    /// Optional retention period requested by the model.
    expires_in_days: Option<u64>,
}

impl RuntimeRememberCandidate {
    /// Converts one validated model candidate into a persistent memory record.
    pub(super) fn into_record(
        self,
        id: String,
        scope: MemoryScope,
        now: u64,
        default_ttl_days: u64,
    ) -> Result<MemoryRecord> {
        let mut record = MemoryRecord::new_with_defaults(
            id,
            scope,
            now,
            now,
            MemorySource::Agent,
            self.priority,
            runtime_remember_memory_content(&self),
        );
        record.kind = self.kind;
        record.state = MemoryState::Active;
        let ttl_days = self.expires_in_days.unwrap_or(default_ttl_days).max(1);
        let duration = ttl_days.checked_mul(86_400).ok_or_else(|| {
            MezError::invalid_state("remember memory expiration duration overflow")
        })?;
        record.expiration_duration_seconds = Some(duration);
        record.expires_at_unix_seconds = now.checked_add(duration);
        if record.expires_at_unix_seconds.is_none() {
            return Err(MezError::invalid_state(
                "remember memory expiration timestamp overflow",
            ));
        }
        record.validate_for_persistence()?;
        Ok(record)
    }
}

/// Builds bounded context source text for no-argument `/remember`.
pub(super) fn runtime_remember_context_source(pane_id: &str, context: &AgentContext) -> String {
    let mut lines = vec![
        format!("Pane: {pane_id}"),
        format!("Context blocks supplied: {}", context.blocks().len()),
    ];
    for (index, block) in context.blocks().iter().enumerate() {
        lines.push(format!(
            "context_block={} source={} label={} content={}",
            index,
            mez_agent::epoch_compaction::provider::source_kind_name(block.source),
            json_escape(&block.label),
            mez_agent::epoch_compaction::provider::redact_content(&block.content)
        ));
    }
    lines.join("\n")
}

/// Builds the provider request that asks the active model for durable memories.
pub(super) fn runtime_model_remember_request(
    profile: &ModelProfile,
    pane_id: &str,
    session_id: &str,
    allowed_actions: mez_agent::AllowedActionSet,
    context_mode: bool,
    source_text: &str,
    default_ttl_days: u64,
) -> Result<ModelRequest> {
    let agent_id = format!("agent-{pane_id}");
    let turn_id = format!("remember-{session_id}-{pane_id}");
    let mode = if context_mode { "context" } else { "statement" };
    Ok(ModelRequest {
        provider: profile.provider.clone(),
        model: profile.model.clone(),
        model_capabilities: profile.model_capabilities.clone(),
        max_input_tokens: None,
        reasoning_effort: profile
            .provider_options
            .get("reasoning_effort")
            .cloned()
            .or_else(|| profile.reasoning_profile.clone()),
        thinking_enabled: profile.thinking_enabled(),
        prompt_cache_retention: profile.provider_options.get("prompt_cache_retention").cloned(),
        latency_preference: profile.latency_preference.clone(),
        max_output_tokens: profile.max_output_tokens(),
        temperature: None,
        prompt_cache_session_id: Some(session_id.to_string()),
        prompt_cache_lineage_id: None,
        turn_id,
        agent_id,
        available_mcp_tools: Vec::new(),
        memory_actions_enabled: false,
                issue_actions_enabled: true,
        interaction_kind: ModelInteractionKind::Memory,
        allowed_actions,
        stop: None,
        messages: vec![
            ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::System,
                placement: mez_agent::ContextPlacement::StablePrefix,
                content: "You are Mezzanine's durable memory generator. Extract only stable, reusable memories and omit credentials, secrets, tokens, sensitive personal data, and transient terminal noise unless the user explicitly supplied the exact statement to remember."
                    .to_string(),
            },
            ModelMessage {
                role: ModelMessageRole::Developer,
                source: ContextSourceKind::DeveloperInstruction,
                placement: mez_agent::ContextPlacement::StablePrefix,
                content: format!("Return exactly one final say action whose text is strict JSON with a top-level `memories` array. Each memory object must contain: `kind` (`preference`, `fact`, `procedure`, `episode`, `warning`, or `scratch`), `priority` (1-255), `summary`, `keywords` array, `cues` array, and `content`. Include optional `expires_in_days` only when the source implies a more appropriate retention period; otherwise omit it and Mezzanine will use the configured default of {default_ttl_days} days. Include only durable information that will help future turns. Make `content` self-contained and retrieval-friendly. For statement mode, use only the supplied statement as source. For context mode, return at most six high-value memories.")
            },
            ModelMessage {
                role: ModelMessageRole::User,
                source: ContextSourceKind::Transcript,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: format!("Remember mode: {mode}\n\n{source_text}"),
            },
        ].into(),
    })
}

/// Parses and validates memory candidates from a model response.
pub(super) fn runtime_remember_candidates_from_response(
    response: &ModelResponse,
) -> Result<Vec<RuntimeRememberCandidate>> {
    let text = response
        .action_batch
        .as_ref()
        .and_then(|batch| {
            batch.actions.iter().find_map(|action| {
                if let AgentActionPayload::Say { text, .. } = &action.payload {
                    Some(text.trim())
                } else {
                    None
                }
            })
        })
        .unwrap_or_else(|| response.raw_text.trim());
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|error| {
        MezError::invalid_state(format!(
            "remember model response was not strict JSON: {error}"
        ))
    })?;
    let memories = value
        .get("memories")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| MezError::invalid_state("remember JSON must contain a memories array"))?;
    memories
        .iter()
        .take(6)
        .map(runtime_remember_candidate_from_value)
        .collect()
}

/// Parses one model-authored memory candidate object.
fn runtime_remember_candidate_from_value(
    value: &serde_json::Value,
) -> Result<RuntimeRememberCandidate> {
    let object = value
        .as_object()
        .ok_or_else(|| MezError::invalid_state("remember memory candidate must be an object"))?;
    let kind = runtime_remember_kind(
        object
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("fact"),
    )?;
    let priority = object
        .get("priority")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(128)
        .clamp(1, 255) as u8;
    let summary = runtime_required_remember_string(object.get("summary"), "summary")?;
    let content = runtime_required_remember_string(object.get("content"), "content")?;
    Ok(RuntimeRememberCandidate {
        kind,
        priority,
        summary,
        keywords: runtime_remember_string_array(object.get("keywords")),
        cues: runtime_remember_string_array(object.get("cues")),
        content,
        expires_in_days: object
            .get("expires_in_days")
            .and_then(serde_json::Value::as_u64),
    })
}

/// Parses a required non-empty string from one `/remember` candidate field.
fn runtime_required_remember_string(
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<String> {
    let text = value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| MezError::invalid_state(format!("remember candidate missing {field}")))?;
    Ok(text.to_string())
}

/// Parses a string array from one optional `/remember` candidate field.
fn runtime_remember_string_array(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .take(16)
        .collect()
}

/// Parses a memory kind name accepted by `/remember` model output.
fn runtime_remember_kind(kind: &str) -> Result<MemoryKind> {
    match kind {
        "preference" => Ok(MemoryKind::Preference),
        "fact" => Ok(MemoryKind::Fact),
        "procedure" => Ok(MemoryKind::Procedure),
        "documentation" => Ok(MemoryKind::Documentation),
        "research" => Ok(MemoryKind::Research),
        "episode" => Ok(MemoryKind::Episode),
        "warning" => Ok(MemoryKind::Warning),
        "scratch" => Ok(MemoryKind::Scratch),
        _ => Err(MezError::invalid_state(format!(
            "unknown remember memory kind `{kind}`"
        ))),
    }
}

/// Formats retrieval-friendly text for one stored `/remember` memory.
fn runtime_remember_memory_content(candidate: &RuntimeRememberCandidate) -> String {
    let mut lines = vec![format!("Summary: {}", candidate.summary)];
    if !candidate.keywords.is_empty() {
        lines.push(format!("Keywords: {}", candidate.keywords.join(", ")));
    }
    if !candidate.cues.is_empty() {
        lines.push(format!("Relevant when: {}", candidate.cues.join("; ")));
    }
    lines.push(format!("Memory: {}", candidate.content));
    lines.join("\n")
}

/// Formats a memory scope for command output.
pub(super) fn runtime_remember_scope_display(scope: &MemoryScope) -> String {
    match scope {
        MemoryScope::Global => "global".to_string(),
        MemoryScope::Project { root } => format!("project:{root}"),
        MemoryScope::Session { session_id } => format!("session:{session_id}"),
        MemoryScope::Window {
            session_id,
            window_id,
        } => format!("window:{session_id}:{window_id}"),
        MemoryScope::Pane {
            session_id,
            pane_id,
        } => format!("pane:{session_id}:{pane_id}"),
        MemoryScope::Agent {
            session_id,
            agent_id,
        } => format!("agent:{session_id}:{agent_id}"),
    }
}

impl RuntimeSessionService {
    /// Executes `/memory` against the persisted persistent-memory enablement flag.
    pub(super) fn execute_agent_shell_memory_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let invocation = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("memory command must be a slash command"))?;
        let arguments = invocation.args.split_whitespace().collect::<Vec<_>>();
        if let ["edit", memory_id] = arguments.as_slice() {
            self.start_memory_external_edit(primary_client_id, pane_id, memory_id)?;
            return Ok(AgentShellCommandOutcome::Mutated {
                command: "memory".to_string(),
                body: format!("memory edit id={memory_id} editor_started=true"),
                visibility: self.agent_shell_visibility_for_pane(pane_id)?,
            });
        }
        let mode = runtime_single_mode_arg(&invocation.args, "memory", "status")?;
        let enabled_before = self.runtime_persistent_memory_enabled();
        if matches!(mode.as_str(), "status" | "show") {
            return Ok(AgentShellCommandOutcome::Display {
                command: "memory".to_string(),
                body: format!(
                    "pane={} enabled={} source=memory.enabled",
                    json_escape(pane_id),
                    enabled_before
                ),
            });
        }
        let enabled = match mode.as_str() {
            "on" => true,
            "off" => false,
            "toggle" => !enabled_before,
            _ => {
                return Err(MezError::invalid_args(
                    "memory slash command expects on, off, toggle, status, edit <id>, or no argument",
                ));
            }
        };
        let report = self.persist_memory_enabled_config(enabled)?;
        let visibility = self.agent_shell_visibility_for_pane(pane_id)?;
        Ok(AgentShellCommandOutcome::Mutated {
            command: "memory".to_string(),
            body: format!(
                "pane={} enabled={} changed={} source=memory.enabled config_path={} deferred={}",
                json_escape(pane_id),
                enabled,
                enabled != enabled_before || report.changed,
                json_escape(&report.path.to_string_lossy()),
                report.deferred
            ),
            visibility,
        })
    }

    /// Executes `/remember` by queuing durable memory generation.
    pub(super) async fn execute_agent_shell_remember_command_async(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        self.queue_agent_shell_remember_command_with_model(pane_id, input)
    }

    /// Queues model-backed durable memory generation and marks the pane active.
    pub(super) fn queue_agent_shell_remember_command_with_model(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let invocation = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("remember command must be a slash command"))?;
        if !self.runtime_persistent_memory_enabled() {
            return Err(MezError::invalid_state(
                "remember requires persistent memory to be enabled; run /memory on first",
            ));
        }
        let visibility = self.agent_shell_visibility_for_pane(pane_id)?;
        let Some(_) = self.integration.config_root() else {
            return Err(MezError::invalid_state(
                "remember requires a configured Mezzanine config root",
            ));
        };
        if self.agent_is_remembering(pane_id) {
            return Err(MezError::conflict(format!(
                "cannot remember while pane {pane_id} is already memorizing"
            )));
        }
        if self.agent_is_compacting(pane_id) {
            return Err(MezError::conflict(format!(
                "cannot remember while pane {pane_id} is compacting"
            )));
        }
        self.require_remember_write_capacity(pane_id)?;
        let _ = self.runtime_prune_expired_persistent_memory_best_effort();
        let source_text = if invocation.args.trim().is_empty() {
            let context = self.agent_context_for_pane_prompt(
                pane_id,
                "[durable memory generation requested]",
                100,
            )?;
            runtime_remember_context_source(pane_id, &context)
        } else {
            format!(
                "Source statement supplied by the user:\n{}",
                invocation.args.trim()
            )
        };
        let agent_id = format!("agent-{pane_id}");
        let (model_profile_name, model_profile) =
            self.active_model_profile_for_pane(pane_id, &agent_id, None)?;
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let request = runtime_model_remember_request(
            &model_profile,
            pane_id,
            &self.session.id.to_string(),
            self.capture_agent_session_allowed_actions_for_pane(pane_id)?,
            invocation.args.trim().is_empty(),
            &source_text,
            self.runtime_memory_default_ttl_days(),
        )?;
        self.queue_agent_remember_task(RuntimeAgentRememberTask {
            budget_capture: None,
            pane_id: pane_id.to_string(),
            conversation_id: self
                .agent_shell_store()
                .get(pane_id)
                .map(|session| session.session_id.clone())
                .unwrap_or_else(|| format!("pane:{pane_id}")),
            accounting_origin: self.capture_agent_accounting_origin_for_pane(pane_id),
            observation_id: crate::storage::token_usage::new_token_usage_event_id(),
            model_profile_name: model_profile_name.clone(),
            model_profile: model_profile.clone(),
            scope: self.runtime_remember_scope_for_pane(pane_id),
            request,
        });
        self.append_agent_status_text_to_terminal_buffer(
            pane_id,
            &format!(
                "agent: memorizing durable context provider={} model={}",
                model_profile.provider, model_profile.model
            ),
        )?;
        Ok(AgentShellCommandOutcome::Mutated {
            command: "remember".to_string(),
            body: format!(
                "pane={} memorizing=true state=queued source=agent-remember model_profile={} provider={} model={}",
                json_escape(pane_id),
                json_escape(&model_profile_name),
                json_escape(&model_profile.provider),
                json_escape(&model_profile.model),
            ),
            visibility,
        })
    }

    /// Applies one model-backed memory result through the transport-neutral transition contract.
    pub(crate) fn apply_agent_remember_transition(
        &mut self,
        event: AgentRememberEvent,
    ) -> Result<RuntimeTransition> {
        let (pane_id, applied) = match event {
            AgentRememberEvent::Completed {
                pane_id,
                observation_id,
                response,
            } => {
                self.record_remember_failure_usage(&pane_id, &observation_id, response.usage);
                (
                    pane_id.clone(),
                    if self.agent_remember_observation_matches(&pane_id, &observation_id) {
                        self.apply_agent_remember_completed_event(&pane_id, *response)?
                    } else {
                        false
                    },
                )
            }
            AgentRememberEvent::Failed {
                pane_id,
                observation_id,
                usage,
                message,
                ..
            } => {
                self.record_remember_failure_usage(&pane_id, &observation_id, usage);
                (
                    pane_id.clone(),
                    if self.agent_remember_observation_matches(&pane_id, &observation_id) {
                        self.apply_agent_remember_failed_event(&pane_id, &message)?
                    } else {
                        false
                    },
                )
            }
        };
        Ok(self.runtime_pane_transition_with_render(
            &pane_id,
            applied,
            Some(RenderInvalidationReason::FullRedraw),
        ))
    }

    /// Settles one `/remember` completion. `true` means the operation was handled,
    /// including local refusal; an outer error denotes failure of runtime authority
    /// or projection rather than a proposal/store disposition.
    pub fn apply_agent_remember_completed_event(
        &mut self,
        pane_id: &str,
        response: ModelResponse,
    ) -> Result<bool> {
        let Some(task) = self.finish_agent_remember_task(pane_id) else {
            return Ok(false);
        };
        let current = self
            .agent_shell_store()
            .get(pane_id)
            .is_some_and(|session| session.session_id == task.conversation_id);
        self.record_remember_failure_usage(pane_id, &task.observation_id, response.usage);
        self.record_agent_provider_quota_usage_for_conversation(
            pane_id,
            &task.conversation_id,
            &response.quota_usage,
        );
        if !current {
            return Ok(false);
        }
        // The exact observation and its usage are settled above. Validate the
        // whole proposal before a record reaches either store; rejection is a
        // local outcome, not a failure of the shared provider driver.
        let now = current_unix_seconds().max(1);
        let ttl = self.runtime_memory_default_ttl_days();
        let proposal =
            runtime_remember_candidates_from_response(&response).and_then(|candidates| {
                if candidates.is_empty() {
                    return Err(MezError::invalid_state(
                        "remember model response did not contain any acceptable memories",
                    ));
                }
                candidates
                    .into_iter()
                    .map(|candidate| {
                        candidate.into_record(new_memory_uuid(), task.scope.clone(), now, ttl)
                    })
                    .collect::<Result<Vec<_>>>()
            });
        let records = match proposal {
            Ok(records) => records,
            Err(error) => {
                self.append_agent_status_text_to_terminal_buffer(
                    pane_id,
                    &format!("agent: remember proposal rejected: {}", error.message()),
                )?;
                return Ok(true);
            }
        };
        self.require_live()?;
        let Some(config_root) = self.integration.config_root() else {
            self.append_agent_status_text_to_terminal_buffer(
                pane_id,
                "agent: remember storage failed: remember requires a configured Mezzanine config root",
            )?;
            return Ok(true);
        };
        let store = PersistentMemoryStore::under_config_root(config_root);
        match store.write_remember_batch(&records) {
            MemoryBatchWrite::Committed => {}
            MemoryBatchWrite::NotCommitted(error) => {
                self.append_agent_status_text_to_terminal_buffer(
                    pane_id,
                    &format!("agent: remember storage failed: {}", error.message()),
                )?;
                return Ok(true);
            }
            MemoryBatchWrite::Uncertain {
                error,
                rollback_error,
            } => {
                let write = RuntimeUncertainRememberWrite {
                    observation_id: task.observation_id,
                    conversation_id: task.conversation_id,
                    store,
                    records,
                    error,
                    rollback_error,
                };
                let message = write.refusal_message();
                self.retain_uncertain_remember_write(pane_id, write)?;
                self.append_agent_status_text_to_terminal_buffer(
                    pane_id,
                    &format!("agent: {message}"),
                )?;
                return Ok(true);
            }
        }
        for record in &records {
            self.upsert_session_memory(record.clone())?;
        }
        self.append_agent_status_text_to_terminal_buffer(
            pane_id,
            &format!(
                "agent: memorized durable context stored={} scope={} source=agent-remember model_profile={} provider={} model={} ids={}",
                records.len(),
                runtime_remember_scope_display(&task.scope),
                task.model_profile_name,
                task.model_profile.provider,
                task.model_profile.model,
                runtime_string_array_json(
                    &records
                        .iter()
                        .map(|record| record.id.clone())
                        .collect::<Vec<_>>()
                )
            ),
        )?;
        Ok(true)
    }

    /// Applies a failed model-backed `/remember` worker result.
    pub fn apply_agent_remember_failed_event(
        &mut self,
        pane_id: &str,
        message: &str,
    ) -> Result<bool> {
        let had_task = self.fail_agent_remember_task(pane_id);
        if had_task {
            self.append_agent_status_text_to_terminal_buffer(
                pane_id,
                &format!("agent: remember failed during provider request: {message}"),
            )?;
        }
        Ok(had_task)
    }

    /// Returns pane ids with queued model-backed durable memory tasks.
    pub fn pending_agent_remember_tasks(&self) -> Vec<String> {
        self.pending_agent_remember_task_ids()
    }

    /// Claims the exact queued memory observation for execution outside the actor.
    /// Stale descriptors and paused owners return no work without consuming a
    /// replacement; provider-construction failure retires this admission.
    pub fn claim_agent_remember_task(
        &mut self,
        pane_id: &str,
        observation_id: &str,
    ) -> Result<Option<RuntimeAgentRememberDispatch>> {
        if self.pending_agent_remember_observation_id(pane_id) != Some(observation_id) {
            return Ok(None);
        }
        if self.agent_is_human_paused(pane_id) {
            return Ok(None);
        }
        self.require_auxiliary_accounting_capacity()?;
        let mut budget_owner = self.claim_runtime_budget_remember(pane_id)?;
        let Some(task) = self.take_pending_agent_remember_task(pane_id) else {
            return Ok(None);
        };
        if !self.agent_is_remembering(pane_id) {
            return Ok(None);
        }
        let provider = match self
            .runtime_model_provider_for_profile(&task.model_profile, "provider_remember")
        {
            Ok(provider) => provider,
            Err(error) => {
                // No worker was issued. Retire only this failed admission here,
                // rather than sending a pane-only failure that could race new work.
                self.apply_agent_remember_failed_event(pane_id, error.message())?;
                return Err(error);
            }
        };
        let delivery = budget_owner
            .as_ref()
            .map(|_| crate::runtime::RuntimeCompactionDispatchDelivery::new());
        let budget = budget_owner
            .as_ref()
            .zip(delivery.as_ref())
            .map(|(owner, delivery)| {
                (
                    (
                        owner.member.namespace.clone(),
                        owner.member.root.as_str().to_owned(),
                    ),
                    delivery.observer(),
                )
            });
        let fence = self.claim_agent_remember_task_state(pane_id, task.clone(), budget);
        if let Some(owner) = &mut budget_owner {
            owner.auxiliary_fence = Some(fence);
        }
        Ok(Some(RuntimeAgentRememberDispatch {
            budget_owner,
            delivery,
            task,
            provider,
        }))
    }

    /// Builds the durable memory scope used for `/remember` records.
    pub(crate) fn runtime_remember_scope_for_pane(&self, pane_id: &str) -> MemoryScope {
        self.agent_effective_working_directory(pane_id)
            .map(|path| MemoryScope::Project {
                root: discover_project_root(&path).to_string_lossy().into_owned(),
            })
            .unwrap_or(MemoryScope::Global)
    }

    /// Builds an async provider dispatch suitable for one runtime-owned model command.
    pub(crate) fn runtime_model_provider_for_profile(
        &mut self,
        model_profile: &ModelProfile,
        audit_operation: &str,
    ) -> Result<RuntimeAgentProviderDispatchProvider> {
        let provider_config = self
            .provider_registry()
            .provider(&model_profile.provider)
            .cloned()
            .ok_or_else(|| {
                MezError::config(format!(
                    "provider `{}` for active model profile is not configured",
                    model_profile.provider
                ))
            })?;
        let api = resolve_provider_api(&provider_config.kind, provider_config.api.as_deref())?;
        self.append_credential_access_audit(
            &model_profile.provider,
            &provider_config.auth_profile,
            audit_operation,
            "requested",
        )?;
        let Some(auth_store) = self.integration.auth_store() else {
            self.append_credential_access_audit(
                &model_profile.provider,
                &provider_config.auth_profile,
                audit_operation,
                "denied",
            )?;
            return Err(MezError::invalid_state(
                "remember requires an attached provider auth store",
            ));
        };
        let endpoint_override = provider_config
            .base_url
            .as_deref()
            .filter(|endpoint| !endpoint.is_empty());
        let provider_options = runtime_effective_provider_options(&provider_config, model_profile);
        let credential_source =
            AuthProfileCredentialSource::new(auth_store, &provider_config.auth_profile);
        let provider_result: Result<RuntimeAgentProviderDispatchProvider> = match api {
            ProviderApiCompatibility::OpenAiResponses => {
                openai_responses_provider_from_auth_store_with_provider_options(
                    &credential_source,
                    &model_profile.provider,
                    endpoint_override,
                    &provider_options,
                    &provider_config.access_support,
                    DEFAULT_PROVIDER_TIMEOUT_MS,
                    ReqwestProviderHttpTransport,
                )
                .map(RuntimeAgentProviderDispatchProvider::OpenAi)
            }
            ProviderApiCompatibility::OpenAiChatCompletions => {
                openai_compatible_provider_from_auth_store_with_provider_options_and_brand(
                    &credential_source,
                    &model_profile.provider,
                    provider_config.kind == "openai",
                    endpoint_override,
                    &provider_options,
                    DEFAULT_PROVIDER_TIMEOUT_MS,
                    ReqwestProviderHttpTransport,
                )
                .map(RuntimeAgentProviderDispatchProvider::OpenAiCompatible)
            }
            ProviderApiCompatibility::DeepSeekChatCompletions => {
                deepseek_chat_completions_provider_from_auth_store_with_provider_options(
                    &credential_source,
                    &model_profile.provider,
                    endpoint_override,
                    DEFAULT_PROVIDER_TIMEOUT_MS,
                    ReqwestProviderHttpTransport,
                )
                .map(RuntimeAgentProviderDispatchProvider::DeepSeek)
            }
            ProviderApiCompatibility::AnthropicMessages => {
                anthropic_provider_from_auth_store_with_provider_options(
                    &credential_source,
                    &model_profile.provider,
                    endpoint_override,
                    &provider_options,
                    DEFAULT_PROVIDER_TIMEOUT_MS,
                    ReqwestProviderHttpTransport,
                )
                .map(RuntimeAgentProviderDispatchProvider::Anthropic)
            }
        };
        match provider_result {
            Ok(provider) => {
                self.append_credential_access_audit(
                    &model_profile.provider,
                    &provider_config.auth_profile,
                    audit_operation,
                    "granted",
                )?;
                Ok(provider)
            }
            Err(error) => {
                self.append_credential_access_audit(
                    &model_profile.provider,
                    &provider_config.auth_profile,
                    audit_operation,
                    "denied",
                )?;
                Err(error)
            }
        }
    }

    /// Returns whether persistent memory is enabled in the live effective config.
    pub(crate) fn runtime_persistent_memory_enabled(&self) -> bool {
        runtime_effective_config_value(self.integration.config_layers())
            .ok()
            .and_then(|root| {
                root.get("memory")
                    .and_then(|memory| memory.get("enabled"))
                    .and_then(serde_json::Value::as_bool)
            })
            .unwrap_or(true)
    }

    /// Returns the configured default memory TTL in days.
    pub(crate) fn runtime_memory_default_ttl_days(&self) -> u64 {
        runtime_effective_config_value(self.integration.config_layers())
            .ok()
            .and_then(|root| {
                root.get("memory")
                    .and_then(|memory| memory.get("default_ttl_days"))
                    .and_then(serde_json::Value::as_u64)
            })
            .filter(|days| *days > 0)
            .unwrap_or(180)
    }

    /// Best-effort prunes expired persistent memory records from disk and session state.
    pub(crate) fn runtime_prune_expired_persistent_memory_best_effort(&mut self) -> usize {
        if !self.runtime_persistent_memory_enabled() {
            return 0;
        }
        let Some(config_root) = self
            .integration
            .config_root()
            .map(|path| path.to_path_buf())
        else {
            return 0;
        };
        let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
        let now = current_unix_seconds().max(1);
        let Ok(pruned) = store.prune_expired(now, false) else {
            return 0;
        };
        for record in &pruned {
            let _ = self.session_memory_mut().delete(&record.id);
        }
        pruned.len()
    }

    /// Persists and applies the configured persistent-memory enablement flag.
    fn persist_memory_enabled_config(
        &mut self,
        enabled: bool,
    ) -> Result<crate::runtime::commands_support::RuntimePersistedConfigMutationBatchReport> {
        let path = self.runtime_primary_config_path_for_agent_command()?;
        runtime_apply_persisted_config_mutation_batch(
            self,
            path,
            &[ConfigMutation {
                path: "memory.enabled".to_string(),
                operation: ConfigMutationOperation::Set(ConfigMutationValue::Boolean(enabled)),
            }],
            "agent/slash:memory",
        )
    }

    /// Finds or creates the private primary config file for slash-command persistence.
    pub(super) fn runtime_primary_config_path_for_agent_command(&mut self) -> Result<PathBuf> {
        if let Some(path) = self
            .integration
            .config_layers()
            .iter()
            .find(|layer| layer.scope == ConfigScope::Primary && layer.path.is_some())
            .and_then(|layer| layer.path.clone())
        {
            return Ok(path);
        }
        let root = self
            .integration
            .config_root()
            .map(|path| path.to_path_buf())
            .ok_or_else(|| {
                MezError::config(
                    "memory slash command requires a configured config root or primary config file",
                )
            })?;
        let path = ConfigPaths::from_root(root).ensure_default_config()?;
        let format = ConfigFormat::from_path(&path)?;
        let text = fs::read_to_string(&path)?;
        self.integration
            .config_layers_mut()
            .push(crate::config::ConfigLayer {
                name: "primary".to_string(),
                path: Some(path.clone()),
                format,
                scope: ConfigScope::Primary,
                trusted: true,
                text,
            });
        Ok(path)
    }
}
