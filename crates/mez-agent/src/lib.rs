//! Provider-independent agent harness and agent protocol state machines.
//!
//! This crate owns model-facing request normalization, MAAP contracts, context
//! assembly, provider behavior, turn negotiation/recovery, action planning,
//! semantic patch planning, scheduler policy, and narrow product integration
//! ports. Product credentials, persistence, transports, process execution, and
//! UI remain behind ports implemented by the root package.

/// Provider-neutral model token accounting contracts.
pub mod accounting;
/// Default provider-facing MAAP action-surface policy.
pub mod action_gates;
/// Provider-independent initial action-result planning.
pub mod action_planning;
/// Provider-independent MAAP action recovery policy.
pub mod action_recovery;
/// Provider-independent MAAP action-result contracts.
pub mod action_result;
/// Provider-independent action-result context and transcript rendering.
pub mod action_result_context;
/// Provider-independent agent-shell session state and display policy.
mod agent_directory;
/// Agent discovery vocabulary and bounds for the `list_agents` action.
pub mod agent_discovery;
/// Provider-independent agent-shell session error contracts.
pub mod agent_shell;
pub use agent_directory::AgentNativeWorkingDirectory;
pub mod agent_shell_session;
/// Provider-independent Anthropic Messages request shaping.
pub mod anthropic;
/// Provider authentication routing contracts.
pub mod auth;
/// Provider-independent automatic model-sizing policy.
pub mod auto_sizing;
/// Internal terminal-report qualification shared by Chat Completions decoders.
mod chat_stream_usage;
/// Model-facing live configuration mutation contracts.
pub mod config_change;
/// Provider-independent agent context validation contracts.
pub mod context;
/// Provider-independent context insertion and replacement policy.
pub mod context_appenders;
/// Provider-independent model-request assembly from canonical context.
pub mod context_assembly;
/// Provider-independent model-context compaction and budgeting.
pub mod context_compaction;
/// Provider-neutral immutable-context continuity diagnostics.
pub mod context_continuity;
/// Skill-related model-context action-surface constraints.
pub mod context_skills;
/// Provider-independent capability-continuation decisions.
pub mod continuation;
/// Provider-independent DeepSeek endpoint and protocol policy.
pub mod deepseek;
/// Provider-independent DeepSeek Chat Completions response parsing.
pub mod deepseek_response;
/// Frozen epoch source packing and bounded auxiliary summary reduction.
pub mod epoch_compaction;
/// Provider-independent action execution ports and transport records.
pub mod execution;
/// Provider-independent agent execution transcript projection.
pub mod execution_transcript;
/// Provider-neutral terminal failure-summary progression.
pub mod failure_summary;
/// Provider-independent complete agent turn orchestration.
pub mod harness;
/// Provider-neutral HTTP request and response contracts.
pub mod http;
/// Dependency-neutral project instruction discovery records and parsing.
pub mod instructions;
/// Canonical storage-independent issue records and validation.
pub mod issues;
/// Provider-independent local-action execution plans.
pub mod local_action;
/// Provider-independent MAAP action batches, parsing, and validation.
pub mod maap;
#[cfg(test)]
mod maap_protocol_tests;
/// Provider-independent agent macro contracts and parsing.
pub mod macro_workflow;
/// Dependency-neutral MCP prompt manifest records.
pub mod mcp;
/// Prompt-facing memory context contracts.
pub mod memory;
/// Per-turn persistent-memory action guardrails.
pub mod memory_guardrail;
/// Product-independent MMP message action lowering and approval identity.
pub mod message_action;
/// Deterministic local-agent message protocol and delivery service state.
pub mod messaging;
/// Typed effective model-capability policy.
pub mod model_capabilities;
/// Provider-neutral model catalog construction and selection policy.
pub mod model_catalog;
/// Process-free semantic execution contracts, independent of shell adapters.
pub mod native_action;
/// Canonical projection of typed native patch confirmation evidence.
pub mod native_result;
pub use model_capabilities::{
    ModelCapabilities, ModelCapabilityMetadataPolicy, OpenAiPromptCacheGeneration,
    OpenAiPromptCacheMode,
};
/// Provider-independent model profile records and selection policy.
pub mod model_profile;
/// Provider-independent successful model response contract.
pub mod model_response;
/// Provider-independent network action planning and result shaping.
pub mod network_action;
/// OpenAI request rendering and prompt-cache diagnostics.
pub mod openai_cache;
/// Provider-independent OpenAI-compatible Chat Completions request shaping.
pub mod openai_chat_completions;
/// Sensitive-content-free OpenAI request continuity diagnostics.
pub mod openai_continuity;
/// Provider-independent OpenAI Responses request construction.
pub mod openai_request;
/// Provider-independent OpenAI Responses API response parsing.
pub mod openai_response;
/// OpenAI request-specific MAAP schema construction.
pub mod openai_schema;
/// Provider-independent completion validation and failure recovery policy.
pub mod outcome;
/// Agent-facing permission identity contracts.
pub mod permissions;
/// Provider-independent progress and rationale de-duplication helpers.
pub mod progress;
/// Provider-neutral prompt profile contracts.
pub mod prompt;
/// Provider-neutral API compatibility contracts.
pub mod provider;
/// Canonical native provider request continuity enforcement.
mod provider_continuity;
/// Secret-safe provider failure diagnostic shaping.
pub mod provider_diagnostics;
/// Provider failure retry and recovery classification.
pub mod provider_error;
/// Provider-native transcript continuity contracts.
pub mod provider_transcript;
/// Dependency-neutral provider quota accounting contracts.
pub mod quota;
/// Provider-independent pane readiness state and override policy.
pub mod readiness;
/// Canonical request-bound recovery observations, separate from retry policy.
pub mod recovery_attribution;
/// Provider-independent complete request-input estimation.
pub mod request_accounting;
/// Provider-response accounting across one agent turn.
pub mod response_progress;
pub mod routed_workflow;
pub mod routing;
/// Provider-independent ambiguous sandbox failure assessment.
pub mod sandbox_assessment;
/// Provider-independent agent scheduling policy and queue state.
pub mod scheduler;
/// Provider-neutral MAAP action-batch schema construction.
pub mod schema;
/// Bounded search values and secret-free plans; no transport or configuration I/O.
pub mod search;
/// Deterministic semantic-patch parsing and path validation.
pub mod semantic_patch;
/// Deterministic semantic-patch matching and shell transaction planning.
pub mod semantic_patch_planning;
/// Secret screening for hidden model-authored continuation notes.
pub mod sensitive_text;
/// Bounded provider-backed session-title generation contracts.
pub mod session_title;
/// Provider-independent shell-source construction helpers.
pub mod shell;
/// Provider-independent shell-wrapper filtering and observation cleanup.
pub mod shell_observation;
/// Structured shell-read observation extraction.
pub mod shell_read_observation;
/// Provider-independent shell-output transport decoding.
pub mod shell_transport;
pub mod skill_discovery;
/// Provider-independent agent skill contracts and parsing.
pub mod skill_workflow;
/// Dependency-neutral agent slash-command registry and parsing.
pub mod slash;
/// Provider-independent subagent cooperation and scope contracts.
pub mod subagent;
/// Provider-independent child-turn result shaping.
pub mod subagent_output;
/// Provider interaction and MAAP action-surface contracts.
pub mod surface;
/// Pure root-session token limits, quantities and checked usage decisions.
pub mod token_budget;
/// Provider-independent transcript projection and persistence contracts.
pub mod transcript;
/// Provider-independent agent turn-ledger error contracts.
pub mod turn;
/// Provider-independent volatile turn activity and advisory guidance.
pub mod turn_activity;
/// Provider-independent agent turn records and ledger state machine.
pub mod turn_ledger;
/// Canonical provider-independent production turn orchestration.
pub mod turn_runner;

pub use accounting::{
    AgentContextUsageSnapshot, LatestModelRequestUsage, ModelTokenUsage, ModelTokenUsageKey,
    ModelTokenUsagePresence, ProjectTokenUsage, agent_context_usage_snapshot,
};
pub use action_gates::apply_default_action_gates;
pub use action_planning::{
    ActionPlanningError, ActionPlanningInput, ActionPlanningResult, PlannedBatchActionResults,
    action_auto_allow_reason, action_supports_auto_allow, failed_turn_execution_without_batch,
    plan_action_result, plan_batch_action_results, plan_semantic_patch_action_result,
    plan_turn_execution_from_batch, say_action_structured_content_json,
    shell_action_structured_content_json, shell_structured_content_with_sandbox_effective_json,
};
pub use action_recovery::{
    ActionRecoveryError, ActionRecoveryResult, BatchContinuationError, BatchContinuationInput,
    BatchContinuationPlan, BatchContinuationRejection, BatchValidationFailure,
    MAAP_REPAIR_EVIDENCE_PREFIX, append_maap_repair_evidence, capability_continuation_request,
    capability_requests_from_batch, disallowed_action_capability_continuation_request,
    maap_repair_request, mixed_capability_continuation_request, plan_batch_continuation,
    validate_batch_allowed_actions,
};
pub use action_result::{
    ActionContentBlock, ActionError, ActionResult, ActionResultContractError,
    ActionResultContractResult, ActionStatus, AgentActionResultIdentity, AgentTurnResultIdentity,
    action_text_content_blocks, turn_state_from_action_results,
};
pub use action_result_context::{
    action_result_context_content, action_result_transcript_content,
    historical_tool_result_context_content,
};
pub use agent_discovery::{
    AGENT_LIST_MAX_CAPABILITIES, AGENT_LIST_MAX_ROWS, AGENT_LIST_MAX_STRING_BYTES, AgentKind,
    AgentListFilter, agent_list_bounded_text, agent_list_text_is_truncated,
};
pub use agent_shell::{
    AgentShellSessionError, AgentShellSessionErrorKind, AgentShellSessionResult,
    validate_agent_shell_required,
};
pub use agent_shell_session::{
    AgentConversationKind, AgentLogLevel, AgentShellSession, AgentShellStore, AgentShellVisibility,
    AgentTranscriptPosition, agent_shell_help_display, agent_shell_mcp_display,
    agent_shell_permissions_display, agent_shell_status_display, agent_shell_visibility_name,
    approval_policy_name, permission_preset_name,
};
pub use anthropic::{
    ANTHROPIC_MESSAGES_ENDPOINT, AnthropicMessagesOptions, AnthropicMessagesResponse,
    AnthropicMessagesStreamDecoder, AnthropicResponseError, DEFAULT_ANTHROPIC_MAX_TOKENS,
    DEFAULT_ANTHROPIC_PROMPT_CACHING, DEFAULT_ANTHROPIC_VERSION,
    anthropic_messages_endpoint_for_base_url, anthropic_messages_request_body,
    anthropic_provider_failure_json, anthropic_request_requires_maap,
    parse_anthropic_messages_provider_body, prepare_anthropic_request_prefix_extension,
};
pub use auth::{ProviderAuthMetadata, ProviderCredentialKind, ProviderCredentialSource};
pub use auto_sizing::{
    AutoSizingConfig, AutoSizingDecision, AutoSizingDispatch, AutoSizingError, AutoSizingExecution,
    AutoSizingFallbackPolicy, AutoSizingResult, AutoSizingRoutingPolicy,
    AutoSizingRoutingSelection, AutoSizingSelection, AutoSizingTargetProfile,
    DEFAULT_AUTO_SIZING_FALLBACK_POLICY, DEFAULT_AUTO_SIZING_LARGE_PROFILE,
    DEFAULT_AUTO_SIZING_MEDIUM_PROFILE, DEFAULT_AUTO_SIZING_ROUTER_PROFILE,
    DEFAULT_AUTO_SIZING_SMALL_PROFILE, apply_auto_sizing_execution_profile,
    auto_sizing_allowed_reasoning_efforts_for_target, auto_sizing_fallback_selection,
    auto_sizing_minimum_context_profile, auto_sizing_reasoning_levels_for_profile,
    auto_sizing_request, auto_sizing_selection_for_explicit_pair,
    auto_sizing_selection_from_response,
};
pub use config_change::{
    CONFIG_CHANGE_OPERATION_NAMES, CONFIG_CHANGE_SETTING_PATH_DESCRIPTION,
    CONFIG_CHANGE_VALUE_DESCRIPTION, ConfigChangeError, ConfigChangeMutationSignature,
    ConfigChangeOperation, ConfigChangeValue, config_change_string_value,
    normalize_config_change_operation, parse_config_change_value,
};
pub use context::{
    AgentContext, AgentContextError, AgentContextResult, AgentRequestAssemblyError,
    AgentRequestAssemblyErrorKind, AgentRequestAssemblyResult, ContextBlock, ContextBlockMetadata,
    ContextBlockOccurrenceId, ContextBlockRecord, ContextCachePolicy, ContextConversationAppend,
    ContextEpochComponent, ContextEpochIdentity, ContextEpochTransition, ContextEventSequence,
    ContextExecutionGroupId, ContextPlacement, ContextRetention, ContextSemanticKind,
    ContextSourceKind, ContextStability, ConversationEvent, ImportedArrivalRewind,
    ImportedExecutionEvent, ModelContextCompactionReport, ModelContextMetadata, ModelMessage,
    ModelMessageRole, ModelMessages, ModelRequest, PreparedModelContext, ProviderContinuityOwner,
    StableContextBlock, StableContextBlockRecord, StableContextSlotId,
    StableContextSourceFingerprint, TrustDomain, context_block_is_compaction_summary,
    context_placement_insertion_index, insert_context_block_by_placement,
    model_context_block_header, model_message_is_compaction_summary,
    validate_context_placement_order, validate_context_required, validate_context_semantics,
};
pub use context::{
    ReplayCompactionInputEstimates, ReplayCompactionNoWork, ReplayCompactionPlan,
    ReplayCompactionPreparation, ReplayConversationId, ReplayEpochCheckpoint, ReplayEpochContext,
    ReplayEpochInputEstimates, ReplayEpochMember, ReplayEpochRevision, ReplayExecutionOwner,
    ReplayExecutionState, ReplayHeadPolicy, ReplayHeadPublication, ReplayInstructionOwner,
    ReplayPeerState, ReplayPreparedCompaction, ReplayProviderProjection, ReplaySummaryIdentity,
    ReplayTailPolicy,
};
pub use context_appenders::{
    EMPTY_PROJECT_GUIDANCE_CONTEXT, MCP_CATALOG_REMOVED_CONTEXT,
    MCP_CATALOG_SNAPSHOT_CONTEXT_LABEL, MCP_INTEGRATIONS_CONTEXT_LABEL,
    MCP_RETRIEVED_MANIFEST_CONTEXT_LABEL_PREFIX, MCP_SERVER_REFERENCE_CONTEXT_LABEL_PREFIX,
    MCP_SERVER_SEARCH_RESULT_CONTEXT_LABEL_PREFIX, append_mcp_context,
    append_mcp_context_for_api_with_configured, append_mcp_context_for_provider,
    append_mcp_context_for_provider_with_configured, append_mcp_context_with_configured,
    append_memory_context, append_permission_policy_context,
    configured_mcp_catalog_snapshot_content, invoked_mcp_tools_for_context,
    invoked_mcp_tools_for_context_with_configured, mcp_retrieved_manifest_for_action_result,
    mcp_server_is_referencable, mcp_server_is_referencable_from_action_result,
    mcp_server_reference_blocks_for_prompt, mcp_server_search_result_for_action_result,
    memory_context_blocks, project_guidance_context_block, set_project_guidance_context,
};
pub use context_assembly::{
    ModelRequestIdentity, assemble_model_request_from_context,
    assemble_model_request_from_context_api_unknown, assemble_model_request_from_context_with_api,
    role_for_context_block,
};
pub use context_compaction::{
    DEFAULT_MODEL_CONTEXT_RETAINED_TAIL_PERCENT, ModelContextCompactionPlan,
    ProviderBudgetProjection, apply_model_context_compaction_plan, model_context_text_word_count,
    plan_model_context_compaction_at_consumed_sequence, plan_model_context_compaction_for_provider,
    plan_model_context_compaction_for_provider_tokens, projected_context_block_input_tokens,
    provider_renders_context_block,
};
pub use context_continuity::{
    ContextBlockDiagnostics, ContextContinuityBreakReason, ContextContinuityDiagnostics,
    ContextContinuitySnapshot, ContextSemanticAggregate, ImmutableContextBlockDigest,
    context_continuity_diagnostics, context_continuity_diagnostics_for_interaction,
    context_continuity_snapshot,
};
pub use context_skills::constrain_skill_actions_for_loaded_context;
pub use continuation::{
    CapabilityAvailability, CapabilityDecision, CapabilityRequest, ProviderResponseAcceptance,
    accept_provider_response, decide_capabilities,
};
pub use deepseek::{
    DEEPSEEK_ACTIONS_MAAP_FUNCTION_TOOL_NAME, DEEPSEEK_CAPABILITY_MAAP_FUNCTION_TOOL_NAME,
    DEEPSEEK_CHAT_COMPLETIONS_ENDPOINT, DEEPSEEK_MODELS_ENDPOINT,
    DEEPSEEK_RESPOND_MAAP_FUNCTION_TOOL_NAME, DeepSeekMaapRequestStrategy,
    deepseek_chat_completions_endpoint_for_base_url,
    deepseek_chat_completions_request_body_with_strategy, deepseek_effective_stream,
    deepseek_maap_request_strategy, deepseek_models_endpoint_for_base_url,
    deepseek_should_retry_with_forced_maap, prepare_deepseek_request_prefix_extension,
};
pub use deepseek_response::{
    DeepSeekChatCompletionsStreamDecoder, DeepSeekResponse, DeepSeekResponseError,
    DeepSeekResponseResult, deepseek_request_requires_maap,
    parse_deepseek_chat_completions_provider_body,
};
pub use execution::{
    ACTION_PRESENTATION_PROGRESS_MAX_SOURCE_BYTES, ActionPresentationComponentIdentity,
    ActionPresentationExecutionIdentity, ActionPresentationProgress, AsyncMcpActionExecutor,
    DEFAULT_AGENT_TURN_TIMEOUT_MS, DEFAULT_NATIVE_SHELL_TIMEOUT_MS, LocalActionExecutor,
    LocalExecutionOutput, LocalExecutionProjectionError, LocalExecutionRequest,
    LocalExecutionTransport, MAX_NATIVE_SHELL_TIMEOUT_MS, McpActionExecutor,
    McpExecutionValidationError, PaneShellExecutor, ShellExecutionOutput, ShellExecutionRequest,
    SpawnedShellExecutor, action_content_blocks_from_json_or_text, agent_native_shell_timeout_ms,
    agent_shell_timeout_ms, agent_turn_remaining_timeout_ms,
    local_execution_output_to_action_result, mcp_response_to_action_result,
    postprocess_local_shell_output, postprocess_shell_action_success_output,
    shell_command_result_content, validate_mcp_execution_request,
    validate_mcp_execution_schema_generation,
};
pub use execution_transcript::{
    AgentTurnExecution, assistant_context_content_for_execution, transcript_entries_for_execution,
};
pub use failure_summary::{
    AgentFailureSummaryNegotiation, AgentFailureSummaryProviderDecision,
    AgentFailureSummaryResponseDecision, FailureSummaryExecutionError,
    failure_summary_execution_from_response,
};
pub use harness::{
    AgentTurnNegotiation, AgentTurnProviderFailureDecision, AgentTurnRecoveryBudget,
    AgentTurnResponseDecision,
};
pub use http::{
    DEFAULT_PROVIDER_CONNECT_TIMEOUT_MS, DEFAULT_PROVIDER_FIRST_BYTE_TIMEOUT_MS,
    DEFAULT_PROVIDER_INTER_CHUNK_TIMEOUT_MS, DEFAULT_PROVIDER_MAX_RESPONSE_BYTES,
    DEFAULT_PROVIDER_MAX_SSE_EVENTS, DEFAULT_PROVIDER_TIMEOUT_MS, IncrementalSseDecoder,
    ProviderHttpError, ProviderHttpErrorKind, ProviderHttpRequest, ProviderHttpResponse,
    ProviderHttpResult, ProviderHttpTimeoutPhase, ProviderHttpTimeouts,
    ProviderSseTerminalDetector, SseEvent, SseParseError, parse_sse_events, parse_sse_events_with,
    provider_sse_event_is_terminal,
};
pub use local_action::{
    LocalActionKind, LocalActionPlan, LocalActionPlanningError, LocalActionPlanningResult,
    LocalActionPolicy, LocalProgramDialect, action_is_local_shell_backed, local_action_plan,
    local_action_policy, local_action_summary,
};
pub use maap::{
    AGENT_OUTPUT_TEXT_DIFF_CONTENT_TYPE, AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE,
    AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE, AgentAction, AgentActionPayload, MaapBatch,
    MaapContractError, MaapContractResult, MaapValidationContext, SayStatus,
    agent_output_content_type_is_diff, agent_output_content_type_is_markdown, is_valid_skill_name,
    normalize_agent_output_content_type, normalize_maap_message_content_type,
    parse_fenced_maap_action_batch, parse_fenced_maap_action_batch_for_turn,
    parse_maap_action_batch_json, parse_maap_action_batch_json_for_turn, parse_maap_action_json,
    parse_maap_batch_objective,
};
pub use macro_workflow::{
    MACRO_FILE_NAME, MACRO_STEPS_HEADING, MAX_MACRO_FILE_BYTES, MAX_MACRO_STEPS, MacroCatalog,
    MacroContractError, MacroDefinition, MacroDiagnostic, MacroJudgeDecision, MacroJudgeOutcome,
    MacroManagedSubagent, MacroPromptInvocation, MacroRunPhase, MacroRunRegistration,
    MacroRunState, MacroRunStep, MacroSource, MacroStep, MacroStepTaskResult, MacroSummary,
    ParsedMacroDocument, is_valid_macro_name, macro_initial_step_prompt,
    macro_judge_decision_from_text, macro_judge_model_request, macro_judge_policy,
    macro_judge_task, macro_message_recipient_agent_id, macro_parent_orchestration_prompt,
    macro_run_state, macro_step_model_request, parse_macro_document, parse_macro_prompt_invocation,
    parse_macro_steps,
};
pub use mcp::{
    AgentShellMcpServerSummary, AgentShellMcpSummary, AgentShellMcpToolSummary,
    DEFAULT_MCP_INSTANCE_MAX_BYTES, DEFAULT_MCP_INSTANCE_MAX_DEPTH, DEFAULT_MCP_INSTANCE_MAX_NODES,
    DEFAULT_MCP_SCHEMA_CACHE_CAPACITY, DEFAULT_MCP_SCHEMA_MAX_BYTES, DEFAULT_MCP_SCHEMA_MAX_DEPTH,
    DEFAULT_MCP_SCHEMA_MAX_NODES, DEFAULT_MCP_SCHEMA_MAX_REFERENCE_BYTES,
    DEFAULT_MCP_SCHEMA_MAX_REFERENCES, DEFAULT_MCP_SCHEMA_REGEX_BACKTRACK_LIMIT,
    DEFAULT_MCP_SCHEMA_REGEX_SIZE_LIMIT, MCP_SCHEMA_GENERATION_PREFIX,
    MCP_SCHEMA_SUPPORTED_DIALECT, McpExecutionRequest, McpExecutionResponse, McpPromptServer,
    McpPromptSummary, McpPromptTool, McpPromptUnavailableServer, McpSchemaDiagnostic,
    McpSchemaFailure, McpSchemaGeneration, McpSchemaLimits, McpSchemaValidator,
    McpServerDiagnostic, is_mcp_schema_generation,
};
pub use memory::{MemoryContextRecord, MemoryContextScope};
pub use memory_guardrail::MemoryActionBudget;
pub use message_action::{
    MESSAGE_APPROVAL_PREVIEW_BYTES, MessageActionPlan, message_action_plan,
    message_action_policy_command, message_payload_digest, message_payload_preview,
};
pub use model_catalog::{
    ModelAvailability, ModelCatalog, ModelCatalogCandidate, ModelCatalogEntry, ModelCatalogInput,
    ModelCatalogSelection, ModelCatalogSelectionError, ModelCatalogSelectionErrorKind,
    ModelCatalogSource, normalize_model_catalog_values,
};
pub use model_profile::{
    ModelProfile, ModelProfileOverrideSource, ModelProfileOverrides, SelectedModelProfile,
    select_model_profile, validate_model_profile_request,
};
pub use model_response::ModelResponse;
pub use network_action::{
    NetworkActionPlan, NetworkActionPlanError, NetworkActionPlanResult, network_action_plan,
    network_action_structured_content_json, network_action_summary,
};
pub use openai_cache::{
    openai_prompt_cache_diagnostics_for_request,
    openai_prompt_cache_diagnostics_for_request_with_stream,
    openai_stable_projection_material_for_request, prepare_openai_request_prefix_extension,
    prepare_openai_request_prefix_extension_with_context,
};
pub use openai_chat_completions::{
    ChatCompletionsResponseEnvelope, OpenAiChatCompletionsOptions, OpenAiChatCompletionsResponse,
    OpenAiChatCompletionsResponseError, OpenAiChatCompletionsStreamDecoder,
    openai_chat_completions_request_body, openai_chat_completions_request_body_with_stream,
    openai_chat_completions_usage, parse_chat_completions_response_envelope,
    parse_openai_chat_completions_response_body,
    prepare_openai_chat_completions_request_prefix_extension,
};
pub use openai_continuity::{
    OpenAiRequestContinuity, OpenAiRequestContinuitySnapshot, OpenAiRequestMessageDigest,
    compare_openai_request_continuity,
};
pub use openai_request::{
    openai_responses_request_body, openai_responses_request_body_with_stream,
    openai_responses_request_body_with_stream_and_cache_comparison,
};
pub use openai_response::{
    OpenAiResponsesStreamDecoder, parse_openai_responses_http_body,
    parse_openai_responses_provider_body, parse_openai_responses_stream_body,
    parse_openai_responses_stream_events,
};
pub use openai_schema::openai_maap_current_action_batch_description;
pub use permissions::{
    AgentShellPermissionSummary, ApprovalPolicy, PermissionEvaluation, PermissionPlanning,
    PermissionPreset, RuleDecision,
};
pub use progress::{
    RationaleSuppression, StreamingActionHeader, StreamingPresentationEvent,
    StreamingPresentationExtractor, StreamingSayEvent, StreamingSayExtractor,
    normalize_progress_say_entry, normalize_rationale_entry, progress_say_entries_are_redundant,
    progress_say_entries_for_execution, progress_say_significant_tokens, progress_say_stem_token,
    progress_say_token_is_stopword, push_progress_say_token, rationale_entries_are_redundant,
    rationale_entries_for_execution, rationale_entry_repeats_existing,
    suppress_redundant_batch_rationale, truncate_context_entry,
};
pub use prompt::{
    AGENT_PROMPT_PROFILE_NAME, AGENT_PROMPT_PROFILE_VERSION, AgentPromptAssetSource,
    AgentPromptError, AgentPromptErrorKind, AgentPromptProfile, AgentPromptResult,
    assemble_agent_system_prompt, validate_agent_prompt_required,
};
pub use provider::{
    ANTHROPIC_MESSAGES_API, CHATGPT_RESPONSES_ENDPOINT, DEEPSEEK_CHAT_COMPLETIONS_API,
    MAAP_ACTION_BATCH_TOOL_NAME, OPENAI_CHAT_COMPLETIONS_API, OPENAI_MODELS_ENDPOINT,
    OPENAI_RESPONSES_API, OPENAI_RESPONSES_ENDPOINT, OpenAiPromptCacheDiagnostics,
    OpenAiPromptCacheKeyDiagnostics, OpenAiRenderedMessages, OpenAiRequestOptions,
    ProviderApiCompatibility, ProviderApiCompatibilityError, ProviderCapabilities,
    ProviderEndpointError, ProviderEndpointErrorKind, ProviderEndpointResult, ProviderModelCatalog,
    ProviderModelCatalogParseError, ProviderModelInfo, ProviderOutputLimitContinuationDisposition,
    ProviderOutputLimitState, ProviderRequestAssemblyError, ProviderRequestAssemblyErrorKind,
    ProviderRequestAssemblyResult, ProviderResponseError, ProviderResponseErrorKind,
    ProviderResponseResult, openai_auto_sizing_response_format,
    openai_current_action_result_entry_text, openai_current_user_prompt_entry_text,
    openai_default_reasoning_levels_for_model, openai_executed_result_entry_text,
    openai_historical_action_result_entry_text, openai_historical_user_prompt_entry_text,
    openai_macro_judge_response_format, openai_models_endpoint_for_responses_endpoint,
    openai_prompt_cache_diagnostics, openai_prompt_cache_key, openai_render_messages,
    openai_request_options, openai_responses_endpoint_for_base_url,
    openai_routed_handoff_response_format, openai_sandbox_failure_assessment_response_format,
    openai_service_tier_for_latency_preference, openai_stable_projection_material,
    parse_openai_models_http_body, parse_openai_models_http_body_with,
    provider_catalog_reasoning_levels, resolve_provider_api, validate_provider_request_required,
};
pub use provider_diagnostics::{
    ProviderMalformedOutputError, provider_error_detail, provider_failure_event_json,
    provider_failure_json, provider_failure_json_with_retry_headers,
    provider_malformed_output_error, provider_malformed_output_failure_json,
    provider_malformed_output_hint, sanitize_provider_diagnostic_text,
    sanitize_provider_failure_payload_json, sanitize_provider_primary_error_text,
};
pub use provider_error::{
    DEFAULT_PROVIDER_RETRY_POLICY, PROVIDER_HTTP_TIMEOUT_FAILURE_CODE, ProviderErrorKind,
    ProviderErrorRetryClass, ProviderRetryPolicy, classify_provider_error_retry,
    provider_error_is_malformed_maap_output, provider_failure_json_is_timeout,
    provider_http_timeout_failure_json, provider_retry_after_delay_ms,
};
pub use provider_transcript::{PROVIDER_TRANSCRIPT_EVENT_MARKER, ProviderTranscriptEvent};
pub use quota::{ProviderQuotaUsage, provider_quota_usage_from_headers};
pub use readiness::{
    BootstrapDecision, PaneReadinessOverride, PaneReadinessOverrideStore, PaneReadinessState,
    ReadinessDecision, ReadinessError, ReadinessErrorKind, ReadinessOverrideRevocation,
    ReadinessResult, decide_bootstrap_before_user_prompt, readiness_decision,
};
pub use request_accounting::{
    ProviderContextInputAttribution, ProviderRequestInputEstimate,
    provider_context_input_attribution, provider_request_fixed_input_estimate,
    provider_request_input_estimate, provider_request_input_estimate_from_body,
    provider_text_input_token_estimate,
};
pub use response_progress::ProviderResponseProgress;
pub use routing::{
    ModelPreset, ModelProfileDefinition, PresetRegistry, ProviderConfig, ProviderModelConfig,
    ProviderModelConfigError, ProviderModelConfigErrorKind, ProviderRegistry, ProviderRoutingError,
    ProviderRoutingResult,
};
pub use sandbox_assessment::{
    SANDBOX_FAILURE_ASSESSMENT_OUTPUT_MAX_BYTES, SandboxFailureAssessment,
    SandboxFailureAssessmentClass, SandboxFailureAssessmentDecision, SandboxFailureAssessmentError,
    SandboxFailureAssessmentEvidence, sandbox_failure_assessment_from_text,
    sandbox_failure_assessment_request,
};
pub use scheduler::{
    AgentScheduler, DEFAULT_MAX_CONCURRENT_AGENTS, DEFAULT_MAX_QUEUED_BYTES,
    DEFAULT_MAX_QUEUED_TURNS, ProviderRetryDispatchResult, ProviderRetryEffect, ProviderRetryEvent,
    ProviderRetryRecovery, ProviderRetryRecoveryResult, ProviderRetryScheduler,
    ProviderRetryTransition, RunningWork, ScheduledWork, ScheduledWorkKind, SchedulerCancellation,
    SchedulerError, SchedulerErrorKind, SchedulerResult, SchedulerSnapshot, runnable_agent_ids,
};
pub use schema::{
    OpenAiMaapToolSurface, maap_action_batch_schema, maap_current_action_batch_description,
    normalize_openai_strict_schema, provider_neutral_schema_digest,
};
pub use semantic_patch::{is_mez_patch_payload, validate_apply_patch_payload};
pub use sensitive_text::sanitize_hidden_model_note;
pub use shell::{
    AgentShellValidationError, AgentShellValidationErrorKind, AgentShellValidationResult,
    DEFAULT_BOOTSTRAP_TIMEOUT_MS, DEFAULT_TOOL_DISCOVERY_TIMEOUT_MS, EnvironmentGroup,
    EnvironmentSignature, FishPrivateSourceInput, ForeignShellLoaderInput, ManagedZshShell,
    ManagedZshTrigger, MarkerToken, SHELL_LAUNCH_MAX_ARTIFACT_BYTES, SHELL_LAUNCH_MAX_ARTIFACTS,
    SHELL_LAUNCH_MAX_TOTAL_ARTIFACT_BYTES, SHELL_OUTPUT_BASE64_MAX_RAW_BYTES,
    SHELL_TRANSACTION_COMMAND_BASE64_LINE_BYTES, ShellChildArgument, ShellChildLaunch,
    ShellClassification, ShellIdentityProbeResult, ShellLaunchArtifact, ShellLaunchArtifactId,
    ShellTransaction, ShellTransactionInput, ShellTransactionOutputTransport, ToolDiscoveryCache,
    ToolInventory, ToolProbe, ZSH_PRIVATE_SOURCE_DATA_MAX_BYTES, ZSH_PRIVATE_SOURCE_FRAME_BYTES,
    ZSH_PRIVATE_SOURCE_MAX_BASE64_BYTES, ZSH_PRIVATE_SOURCE_MAX_BYTES,
    ZSH_PRIVATE_SOURCE_MAX_CHUNKS, ZSH_PRIVATE_SOURCE_MAX_FRAMES,
    ZSH_PRIVATE_SOURCE_MAX_RECORD_BYTES, ZshPrivateSourceInput, agent_subshell_enter_command,
    agent_subshell_enter_command_with_shell_compatibility,
    agent_subshell_enter_command_with_shell_compatibility_and_exit_marker,
    agent_subshell_enter_command_with_zsh_history_token, agent_subshell_exit_marker_bytes,
    bash_private_handoff_cancel_input, bash_private_handoff_source_input,
    bash_private_source_input, bootstrap_script, bootstrap_script_for_classification,
    dependency_free_foreign_shell_loader_command, dependency_free_foreign_shell_loader_input,
    fish_agent_subshell_exit_input, fish_bootstrap_script, fish_private_source_cancel_input,
    fish_private_source_input, fish_quote, parse_bootstrap_env_output,
    parse_shell_identity_probe_output, posix_shell_history_suppression_finish,
    posix_shell_history_suppression_start, readiness_probe_command_for_classification,
    shell_command_contains_unquoted_heredoc, shell_identity_probe_command, shell_quote,
    tool_discovery_script, validate_agent_authored_shell_command, validate_resolved_shell_path,
    validate_shell_marker_token, zsh_private_source_cancel_input, zsh_private_source_input,
};
pub use shell_read_observation::{
    ShellReadObservation, ShellReadObservationKind, ShellReadRange,
    shell_read_observations_for_command,
};
pub use shell_transport::{
    SHELL_OUTPUT_BASE64_BEGIN_MARKER, SHELL_OUTPUT_BASE64_DROPPED_BYTES_MARKER,
    SHELL_OUTPUT_BASE64_END_MARKER, SHELL_STATUS_BASE64_BEGIN_MARKER,
    SHELL_STATUS_BASE64_END_MARKER, ShellStatusTransportError, ShellTransportDecodeResult,
    ShellTransportDiagnostics, decode_shell_output_transport,
    decode_shell_output_transport_with_diagnostics, decode_shell_status_transport,
};
pub use skill_workflow::{
    ParsedSkillDocument, SKILL_ADDITIONAL_CONTEXT_HEADING, SKILL_FILE_NAME, SkillActionContext,
    SkillActionPlan, SkillCatalog, SkillContractError, SkillDiagnostic, SkillDocument,
    SkillPromptInvocation, SkillSource, SkillSummary, parse_skill_document,
    parse_skill_prompt_invocation, plan_skill_action, skill_action_context_from_blocks,
    skill_context_text, skill_load_action_result, split_skill_front_matter,
};
pub use slash::{
    SlashCommandEffect, SlashCommandInvocation, SlashCommandParseError, SlashCommandSpec,
    baseline_slash_commands, parse_slash_command,
};
pub use subagent::{
    ActiveWriteScope, BuiltinSubagentRole, CooperationMode, DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
    DefaultSubagentScopeEnforcement, ScopeConflict, ScopeRegistry, SubagentApprovalProvenance,
    SubagentContractError, SubagentContractErrorKind, SubagentContractResult, SubagentLifetime,
    SubagentParentAuthority, SubagentParentFilesystemBounds, SubagentProfile,
    SubagentScopeDeclaration, SubagentScopeEnforcement, SubagentSessionMode, SubagentSpawnRequest,
    builtin_role_name, builtin_subagent_profiles, subagent_action_scope_violation,
    subagent_scope_enforcement,
};
pub use subagent_output::subagent_task_output_for_execution;
pub use surface::{
    AgentCapability, AllowedAction, AllowedActionSet, ModelInteractionKind, SpawnAgentSizeOption,
    SpawnAgentSizing, SubagentSessionLineage,
};
pub use transcript::{
    TRANSCRIPT_CONTEXT_EVENT_MARKER, TranscriptContextEvent, TranscriptContractError,
    TranscriptEntry, TranscriptPersistence, TranscriptRole,
};
pub use turn::{
    AgentTurnLedgerError, AgentTurnLedgerErrorKind, AgentTurnLedgerResult, AgentTurnState,
    AgentTurnTrigger, validate_turn_required,
};
pub use turn_activity::{
    AgentNetworkActionHistory, AgentNetworkActionKind, AgentNetworkActionRecord,
    AgentShellDispatchHistory, AgentTurnSteering, agent_turn_steering_context_content,
    shell_command_looks_like_validation,
};
pub use turn_ledger::{AgentTurnLedger, AgentTurnRecord};
pub use turn_runner::{
    AgentTurnEnvironment, AgentTurnLimits, AgentTurnProviderFailure,
    DEFAULT_AGENT_TURN_INTERACTION_LIMIT, DEFAULT_MAAP_REPAIR_ATTEMPT_LIMIT,
    append_request_state_transition, apply_model_request_control, run_agent_turn_async,
    run_agent_turn_async_with_limits, select_model_interaction_kind,
};
