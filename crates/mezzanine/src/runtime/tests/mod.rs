//! Purpose-named runtime regression tests.
//!
//! Shared fixtures remain at parent scope while bounded child modules own
//! behavior-specific tests. Numbered chunks and flattened includes are prohibited.

// Regression coverage for the runtime tests subsystem.
//
// These tests describe the behavior protected by the repository
// specification and workflow guidance. Keeping the scenarios documented
// makes failures easier to map back to the user-visible contract.

// Runtime module tests.

use super::{
    ActionStatus, AgentId, AgentShellVisibility, AgentTurnRecord, AgentTurnState, ApprovalPolicy,
    AuditLog, AuthStore, AuxiliarySocketKind, BlockedApprovalRequest, CommandRuleScope,
    ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationOperation, ConfigMutationValue,
    ConfigScope, ContextBlock, ContextSourceKind, ControlConnectionState, CooperationMode,
    EventAudience, EventKind, HookEvent, HostClipboardEvent, JoinedSubagentDependency,
    MEZ_ENV_FIELD_SEPARATOR, MemoryRecord, ModelProfile, OsString, PaneExitUpdate,
    PaneReadinessState, Path, PathBuf, ProjectTrustStore, Result, RuleDecision, RuleMatch,
    RunningShellTransactionKind, RunningShellTransactionRef, RuntimeEnv, RuntimeLifecycleState,
    RuntimeRegistryUpdatePlan, RuntimeSessionService, RuntimeSideEffect, RuntimeSubagentLineage,
    RuntimeSubagentPlacement, SenderIdentity, SocketDirectorySource, SplitDirection,
    SubagentWaitPolicy, TrustDecision, UnixStream, authorize_unix_peer, authorize_unix_peer_uid,
    auxiliary_socket_path_for_control_socket, bind_control_socket, default_socket_directory,
    effective_uid, ensure_private_socket_directory, fs, json_escape, pane_environment,
    pane_environment_with_term, prune_stale_socket_files_in_directory,
    runtime_apply_persisted_config_mutation_batch, runtime_cooperation_mode,
    runtime_hook_event_for_lifecycle, runtime_hook_event_name, runtime_marker_for_action,
    socket_path_for_name, unix_peer_uid,
};
use crate::MezError;
use crate::host::terminal::{
    AttachedTerminalClientStepPlan, HostClipboard, MouseAction, PaneAgentStatusField,
    TerminalClientLoopAction, TerminalClientLoopConfig,
};
use crate::integrations::agent::provider::ModelProvider;
use crate::integrations::agent::slash::AgentShellCommandOutcome;
use crate::storage::snapshot::SnapshotRepository;
use crate::storage::transcript::AgentTranscriptStore;
use crate::test_support::runtime::{RuntimeServiceFixture, SessionFixture};
use base64::Engine;
use mez_agent::AgentLogLevel;
use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
use mez_agent::{ScheduledWork, ScheduledWorkKind, SubagentSpawnRequest};
use mez_mux::clipboard::ClipboardPasteSourceKind;
use mez_mux::copy::CopyPosition;
use mez_mux::input::{KeyChord, KeyCode, MuxAction, PaneFocusDirection, classify_direct_binding};
use mez_mux::presentation::ClientViewRole;
use mez_mux::session::{Session, SessionState};
use mez_terminal::DEFAULT_PANE_TERM;
use mez_terminal::{TerminalColor, TerminalOscEvent, TerminalScreen, TerminalStyledLine};
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use unicode_width::UnicodeWidthStr;

const EXPECTED_MARKDOWN_BLOCK_DIVIDER_GLYPH: char = '─';
const EXPECTED_MARKDOWN_INLINE_CODE_FOREGROUND: TerminalColor =
    TerminalColor::Rgb(0xe6, 0xe6, 0xe6);
const EXPECTED_MARKDOWN_TABLE_ALTERNATE_ROW_FOREGROUND: TerminalColor =
    TerminalColor::Rgb(0xe6, 0xe6, 0xe6);

/// Monotonic suffix for runtime test temporary directories in this process.
static NEXT_TEMP_ROOT_ID: AtomicU64 = AtomicU64::new(0);

/// Test-only canonical event projection used to assert causal identity rather
/// than relying on rendered text or block placement alone.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CanonicalEventOracleRecord {
    sequence: u64,
    execution_group_id: Option<String>,
    source: ContextSourceKind,
    semantic_kind: mez_agent::ContextSemanticKind,
    retention: mez_agent::ContextRetention,
    provider_owner: Option<mez_agent::ProviderContinuityOwner>,
    label: String,
}

/// Captures the complete causal metadata of durable conversation chronology.
fn canonical_event_oracle(context: &mez_agent::AgentContext) -> Vec<CanonicalEventOracleRecord> {
    context
        .chronology()
        .iter()
        .map(|event| CanonicalEventOracleRecord {
            sequence: event.sequence().get(),
            execution_group_id: event
                .execution_group_id()
                .map(|group| group.as_str().to_string()),
            source: event.block().source,
            semantic_kind: event.semantic_kind(),
            retention: event.retention(),
            provider_owner: event.provider_owner().cloned(),
            label: event.block().label.clone(),
        })
        .collect()
}

/// Inserts one synthetic block through the same checked context boundary used
/// by production producers.
///
/// Runtime tests occasionally need deliberately large or provider-specific
/// context without executing the action that would normally create it. The
/// helper preserves that fixture capability while ensuring tests cannot mutate
/// the durable vector behind the causal metadata ledger.
fn insert_test_context_block(context: &mut mez_agent::AgentContext, block: ContextBlock) {
    let semantic_kind = block.semantic_kind();
    let retention = block.retention();
    let recoverable_for_compaction = block.recoverable_for_compaction();
    if block.source == ContextSourceKind::ActionResult {
        let group_id = mez_agent::ContextExecutionGroupId::new(format!(
            "synthetic-test-execution:{}",
            context.event_sequence_high_water_mark().saturating_add(1)
        ))
        .unwrap();
        context
            .append_assistant_event(
                "synthetic test assistant action",
                "synthetic action request corresponding to injected evidence",
                group_id.clone(),
            )
            .unwrap();
        context
            .append_evidence_event(
                block.source,
                block.label,
                block.content,
                group_id,
                None,
                recoverable_for_compaction,
            )
            .unwrap();
        return;
    }
    context
        .insert_typed_block(block, semantic_kind, retention, recoverable_for_compaction)
        .unwrap();
}

/// Commits the assistant side of one synthetic provider execution before a
/// test drives a lower recovery or settlement boundary directly.
///
/// Production provider-result application performs this step before any action
/// evidence can settle. Tests that bypass that actor boundary must reproduce
/// the same causal precondition instead of relying on orphan result fixtures.
fn append_test_execution_assistant_context(
    service: &mut RuntimeSessionService,
    turn: &AgentTurnRecord,
    execution: &mez_agent::AgentTurnExecution,
) {
    service
        .append_agent_execution_chronology(turn, execution)
        .unwrap();
}

/// Returns the rendered style active at one displayed terminal column.
///
/// # Parameters
/// - `line`: The styled terminal line to inspect.
/// - `column`: The zero-based display column within the line.
fn styled_line_rendition_at(
    line: &TerminalStyledLine,
    column: usize,
) -> mez_terminal::GraphicRendition {
    line.style_spans
        .iter()
        .rev()
        .find(|span| column >= span.start && column < span.start.saturating_add(span.length))
        .map(|span| span.rendition)
        .unwrap_or_default()
}

/// Returns the display column at which one text fragment starts.
///
/// # Parameters
/// - `line`: The rendered terminal line to inspect.
/// - `needle`: The text fragment whose starting column is needed.
fn display_column_for_fragment(line: &str, needle: &str) -> usize {
    let byte_index = line
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} missing from {line:?}"));
    UnicodeWidthStr::width(&line[..byte_index])
}

/// Rejoins physical agent-log rows for assertions about semantic message text.
///
/// Pane-log presentation may insert a repeated gutter and hanging indentation
/// at configured wrap boundaries. Tests that do not care about those physical
/// boundaries should compare this normalized logical text instead.
fn normalized_pane_log_text(text: &str) -> String {
    text.lines()
        .map(|line| {
            line.strip_prefix("│ ")
                .or_else(|| line.strip_prefix("▐ "))
                .unwrap_or(line)
                .trim()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the expected full-width markdown frame row for a pane.
fn expected_markdown_block_divider_line(columns: usize) -> String {
    format!(
        "│ {}",
        EXPECTED_MARKDOWN_BLOCK_DIVIDER_GLYPH
            .to_string()
            .repeat(columns.saturating_sub("│ ".chars().count()))
    )
}

/// Runs the effective uid for tests operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub(crate) fn effective_uid_for_tests() -> u32 {
    super::current_effective_uid()
}

use crate::control::{decode_control_frame, encode_control_body};
use crate::host::shell::{ResolvedShell, ShellSource};
use crate::storage::registry::{RegistrySessionState, SessionRegistry};
use mez_core::ids::IdFactory;
use mez_mux::layout::Size;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// Exposes pane-input fields from canonical runtime side effects in assertions.
trait RuntimeSideEffectTestExt {
    /// Returns pane id, bytes, and priority for a pane-input side effect.
    fn pane_input_parts(&self) -> (&str, &[u8], bool);
}

impl RuntimeSideEffectTestExt for RuntimeSideEffect {
    fn pane_input_parts(&self) -> (&str, &[u8], bool) {
        match self {
            RuntimeSideEffect::WritePaneInput { pane_id, bytes } => (pane_id, bytes, false),
            RuntimeSideEffect::WritePaneInputPriority { pane_id, bytes } => (pane_id, bytes, true),
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::WriteInput { bytes },
            } => (&instance.pane_id, bytes, false),
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
            } => (&instance.pane_id, &delivery.bytes, delivery.priority),
            RuntimeSideEffect::WritePaneShellInput { pane_id, delivery } => {
                (pane_id, &delivery.bytes, delivery.priority)
            }
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::WriteInputPriority { bytes },
            } => (&instance.pane_id, bytes, true),
            effect => panic!("expected pane-input side effect, got {effect:?}"),
        }
    }
}

/// Returns only pane-input effects from a transition effect sequence.
fn pane_input_effects(effects: &[RuntimeSideEffect]) -> Vec<&RuntimeSideEffect> {
    effects
        .iter()
        .filter(|effect| {
            matches!(
                effect,
                RuntimeSideEffect::WritePaneInput { .. }
                    | RuntimeSideEffect::WritePaneInputPriority { .. }
                    | RuntimeSideEffect::WritePaneShellInput { .. }
                    | RuntimeSideEffect::PaneProcessIo {
                        effect: crate::runtime::PaneProcessIoEffect::WriteInput { .. }
                            | crate::runtime::PaneProcessIoEffect::WriteShellInput { .. }
                            | crate::runtime::PaneProcessIoEffect::WriteInputPriority { .. },
                        ..
                    }
            )
        })
        .collect()
}

/// Decodes all bounded POSIX wrapper transports concatenated in pane input.
///
/// Runtime handoff input can contain both the persistent child-shell handoff
/// and its bootstrap transaction wrapper. Structural assertions should inspect
/// their reconstructed shell source while delivery tests inspect the bounded
/// assignment records themselves.
fn decoded_posix_shell_wrapper_sources(transport: &str) -> String {
    const FIRST_PREFIX: &str = "MEZ_WRAPPER_B64='";
    const APPEND_PREFIX: &str = "MEZ_WRAPPER_B64=$MEZ_WRAPPER_B64'";
    let mut encoded_sources = Vec::new();
    let mut encoded = String::new();
    for line in transport.lines() {
        if let Some(chunk) = line.strip_prefix(FIRST_PREFIX) {
            if !encoded.is_empty() {
                encoded_sources.push(std::mem::take(&mut encoded));
            }
            encoded.push_str(
                chunk
                    .split_once('\'')
                    .map(|(chunk, _)| chunk)
                    .expect("wrapper base64 assignments should remain shell quoted"),
            );
        } else if let Some(chunk) = line.strip_prefix(APPEND_PREFIX) {
            encoded.push_str(
                chunk
                    .split_once('\'')
                    .map(|(chunk, _)| chunk)
                    .expect("wrapper base64 assignments should remain shell quoted"),
            );
        }
    }
    if !encoded.is_empty() {
        encoded_sources.push(encoded);
    }
    encoded_sources
        .into_iter()
        .map(|encoded| {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("wrapper transport should contain valid standard base64");
            String::from_utf8(decoded).expect("generated wrapper source should be valid UTF-8")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Defines the TEST HOST CLIPBOARD WRITES static used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
static TEST_HOST_CLIPBOARD_WRITES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Defines the TEST HOST CLIPBOARD TEST LOCK static used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
static TEST_HOST_CLIPBOARD_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Runs the record host clipboard copy operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn record_host_clipboard_copy(content: &str) -> bool {
    TEST_HOST_CLIPBOARD_WRITES
        .lock()
        .unwrap()
        .push(content.to_string());
    true
}

/// Records a host clipboard copy attempt while reporting adapter failure.
///
/// Runtime clipboard tests use this backend to prove that the mux-approved
/// internal effect survives a failed best-effort product host effect.
fn record_failed_host_clipboard_copy(content: &str) -> bool {
    TEST_HOST_CLIPBOARD_WRITES
        .lock()
        .unwrap()
        .push(content.to_string());
    false
}

/// Runs the empty host clipboard read operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn empty_host_clipboard_read() -> Option<String> {
    None
}

/// Runs the test session operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn test_session() -> Session {
    SessionFixture::new().build()
}

/// Runs the test runtime service operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn test_runtime_service() -> RuntimeSessionService {
    RuntimeServiceFixture::new().build()
}

/// Runs the test runtime service with size operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn test_runtime_service_with_size(size: Size) -> RuntimeSessionService {
    RuntimeServiceFixture::new().size(size).build()
}

/// Configures direct runtime fixtures for pane-shell protocol scenarios.
///
/// Production defaults use native transport and platform-specific sandboxing;
/// tests that assert pane bootstrap and parent-shell behavior select their
/// required legacy execution boundary explicitly.
fn configure_pane_shell_protocol_fixture(service: &mut RuntimeSessionService) {
    service.enable_legacy_managed_startup_for_tests();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "pane-shell-protocol-fixture".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nshell_mode = \"pane\"\n[permissions]\nsandbox = \"policy-only\"\n"
                .to_string(),
        }])
        .unwrap();
}

/// Configures pane-shell mode while preserving production unmanaged startup.
fn configure_unmanaged_pane_shell_protocol_fixture(service: &mut RuntimeSessionService) {
    service.disable_legacy_managed_startup_for_tests();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "unmanaged-pane-shell-protocol-fixture".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nshell_mode = \"pane\"\n[permissions]\nsandbox = \"policy-only\"\n"
                .to_string(),
        }])
        .unwrap();
}

/// Resolves a bash binary for tests that need to exercise interactive bash
/// parent-shell behavior rather than the fallback POSIX shell.
fn bash_path_for_tests() -> Option<PathBuf> {
    ["/usr/bin/bash", "/bin/bash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| {
            fs::metadata(path)
                .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Runs the mark test pane ready operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn mark_test_pane_ready(service: &mut RuntimeSessionService, pane_id: &str) {
    service.set_pane_readiness(pane_id, PaneReadinessState::Ready);
}

/// Builds one privacy-sensitive environment fixture for model-context tests.
///
/// Host, user, raw PATH, and manager paths must influence the internal digest
/// without entering the model-visible projection as clear text.
fn test_environment_signature(working_directory: &Path) -> mez_agent::EnvironmentSignature {
    mez_agent::EnvironmentSignature::new(
        "linux",
        "x86_64",
        None,
        "private-test-host",
        "private-test-user",
        None,
        "/bin/sh",
        mez_agent::ShellClassification::PosixSh,
        None,
        Some("/private/toolchain/bin:/usr/bin".to_string()),
        working_directory.to_string_lossy(),
        Some(working_directory.to_string_lossy().into_owned()),
        true,
        None,
        vec!["venv:/private/virtual-environment".to_string()],
    )
    .unwrap()
}

/// Runs the temp root operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn temp_root(name: &str) -> PathBuf {
    let unique = NEXT_TEMP_ROOT_ID.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "mez-runtime-{name}-{}-{unique}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root.canonicalize()
        .expect("runtime test temporary root should canonicalize")
}

/// Carries Runtime Echo Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
struct RuntimeEchoProvider;

/// Runs the runtime complete batch operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_complete_batch(turn_id: impl Into<String>) -> mez_agent::MaapBatch {
    runtime_complete_batch_for(turn_id, "agent-%1")
}

/// Runs the runtime complete batch for operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_complete_batch_for(
    _turn_id: impl Into<String>,
    _agent_id: impl Into<String>,
) -> mez_agent::MaapBatch {
    mez_agent::MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![mez_agent::AgentAction {
            id: "say-1".to_string(),

            payload: mez_agent::AgentActionPayload::Say {
                status: mez_agent::SayStatus::Final,
                text: "Done.".to_string(),
                content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
            },
        }],
    }
}

impl ModelProvider for RuntimeEchoProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        "runtime-echo"
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        Ok(mez_agent::ModelResponse {
            provider: self.provider_id().to_string(),
            model: request.model.clone(),
            raw_text: "done".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(runtime_complete_batch(request.turn_id.clone())),
            provider_transcript_events: Vec::new(),
        })
    }
}

/// Carries Runtime Failing Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
struct RuntimeFailingProvider;

impl ModelProvider for RuntimeFailingProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        "runtime-fail"
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, _request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        Err(MezError::invalid_state("provider API request failed").with_provider_failure_json(
            r#"{"status_code":400,"error":{"message":"stream must be set to true","type":"invalid_request_error","code":"missing_required_parameter"}}"#,
        ))
    }
}

/// Carries Runtime Provider Raw Text Failing Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
struct RuntimeProviderRawTextFailingProvider;

impl ModelProvider for RuntimeProviderRawTextFailingProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        "runtime-raw-fail"
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, _request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        Err(
            MezError::invalid_args("provider MAAP output is malformed: missing turn_id")
                .with_provider_raw_text("{\"protocol\":\"maap/1\",\"actions\":[]}")
                .with_provider_failure_json(
                    r#"{"type":"malformed_model_output","error":{"kind":"invalid_args","message":"missing turn_id"},"output":{"format":"json","bytes":34,"top_level_keys":["actions","protocol"]}}"#,
                ),
        )
    }
}

/// Carries Runtime Batch Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
struct RuntimeBatchProvider {
    /// Stores the response value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    response: mez_agent::ModelResponse,
}

/// Carries Runtime Batch Failing Provider state for this subsystem.
///
/// The type keeps a failing provider under the `runtime-batch` id so tests can
/// exercise provider-continuation failures after a successful first batch.
struct RuntimeBatchFailingProvider;

impl ModelProvider for RuntimeBatchFailingProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, _request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        Err(MezError::invalid_state(
            "provider continuation failed after shell command result",
        ))
    }
}

/// Infers the coarse capability needed to reach a runtime test response.
///
/// Most runtime tests are concerned with dispatch behavior after the model has
/// selected an executable action. The production runner now performs a
/// non-executing capability round-trip first, so test providers synthesize that
/// request when their fixed response contains executable actions.
fn runtime_capability_for_response(
    response: &mez_agent::ModelResponse,
) -> Option<mez_agent::AgentCapability> {
    response
        .action_batch
        .as_ref()?
        .actions
        .iter()
        .find_map(|action| match &action.payload {
            mez_agent::AgentActionPayload::ShellCommand { .. }
            | mez_agent::AgentActionPayload::ApplyPatch { .. } => {
                Some(mez_agent::AgentCapability::Shell)
            }
            mez_agent::AgentActionPayload::WebSearch { .. } => {
                Some(mez_agent::AgentCapability::NetworkSearch)
            }
            mez_agent::AgentActionPayload::FetchUrl { .. } => {
                Some(mez_agent::AgentCapability::NetworkFetch)
            }
            mez_agent::AgentActionPayload::McpServerSearch { .. }
            | mez_agent::AgentActionPayload::McpServerGet { .. }
            | mez_agent::AgentActionPayload::McpCall { .. } => {
                Some(mez_agent::AgentCapability::Mcp)
            }
            mez_agent::AgentActionPayload::SendMessage { .. }
            | mez_agent::AgentActionPayload::SpawnAgent { .. }
            | mez_agent::AgentActionPayload::CloseAgent { .. } => {
                Some(mez_agent::AgentCapability::Subagent)
            }
            mez_agent::AgentActionPayload::ConfigChange { .. } => {
                Some(mez_agent::AgentCapability::ConfigChange)
            }
            mez_agent::AgentActionPayload::IssueAdd { .. }
            | mez_agent::AgentActionPayload::IssueUpdate { .. }
            | mez_agent::AgentActionPayload::IssueQuery { .. }
            | mez_agent::AgentActionPayload::IssueDelete { .. } => {
                Some(mez_agent::AgentCapability::Issues)
            }
            mez_agent::AgentActionPayload::Say { .. }
            | mez_agent::AgentActionPayload::RequestCapability { .. }
            | mez_agent::AgentActionPayload::RequestSkills
            | mez_agent::AgentActionPayload::CallSkill { .. }
            | mez_agent::AgentActionPayload::Wait { .. }
            | mez_agent::AgentActionPayload::Complete
            | mez_agent::AgentActionPayload::Abort { .. }
            | mez_agent::AgentActionPayload::MemorySearch { .. }
            | mez_agent::AgentActionPayload::ListAgents { .. }
            | mez_agent::AgentActionPayload::MemoryStore { .. } => None,
        })
}

/// Builds the synthetic capability response used by runtime test providers.
fn runtime_capability_response(
    provider_id: &str,
    request: &mez_agent::ModelRequest,
    capability: mez_agent::AgentCapability,
) -> mez_agent::ModelResponse {
    mez_agent::ModelResponse {
        provider: provider_id.to_string(),
        model: request.model.clone(),
        raw_text: format!("request {}", capability.as_str()),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(mez_agent::MaapBatch {
            rationale: "test action batch rationale".to_string(),

            actions: vec![mez_agent::AgentAction {
                id: "capability-1".to_string(),

                payload: mez_agent::AgentActionPayload::RequestCapability {
                    capability,
                    reason: format!("need {} actions for this runtime test", capability.as_str()),
                },
            }],
        }),
        provider_transcript_events: Vec::new(),
    }
}

/// Runs the runtime model profile operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_model_profile(provider: &str, model: &str) -> ModelProfile {
    ModelProfile {
        provider: provider.to_string(),
        model: model.to_string(),
        model_capabilities: Default::default(),
        reasoning_profile: None,
        latency_preference: None,
        multimodal_required: false,
        provider_options: std::collections::BTreeMap::new(),
        safety_tier: None,
    }
}

/// Builds the complete provider-bound context for one active runtime test turn.
///
/// Durable chronology remains cache eligible while expanded action output is
/// added only through the request-local suffix. Tests that verify what the
/// next model call can observe must inspect this prepared projection rather
/// than the durable context alone.
fn runtime_prepared_context_for_turn(
    service: &RuntimeSessionService,
    turn_id: &str,
) -> mez_agent::AgentContext {
    let turn = service
        .agent_turn_ledger()
        .turn(turn_id)
        .cloned()
        .expect("runtime test turn should exist");
    let durable = service
        .agent_turn_contexts()
        .get(turn_id)
        .cloned()
        .expect("runtime test turn context should exist");
    let (prepared, _) = service
        .prepare_agent_turn_model_context(
            &turn,
            durable,
            &service.mcp_registry().prompt_summary(),
            &runtime_model_profile("runtime-batch", "test"),
        )
        .expect("runtime test provider context should prepare");
    prepared.to_agent_context()
}

impl ModelProvider for RuntimeBatchProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        if request.interaction_kind == mez_agent::ModelInteractionKind::CapabilityDecision
            && let Some(capability) = runtime_capability_for_response(&self.response)
        {
            return Ok(runtime_capability_response(
                self.provider_id(),
                request,
                capability,
            ));
        }
        Ok(self.response.clone())
    }
}

/// Builds a simple `say` response for runtime provider tests.
fn runtime_say_response(turn_id: &str, text: &str, final_turn: bool) -> mez_agent::ModelResponse {
    runtime_say_response_for_agent(turn_id, "agent-%1", text, final_turn)
}

/// Builds a simple `say` response for a selected runtime agent.
fn runtime_say_response_for_agent(
    _turn_id: &str,
    _agent_id: &str,
    text: &str,
    final_turn: bool,
) -> mez_agent::ModelResponse {
    mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: text.to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(mez_agent::MaapBatch {
            rationale: "test action batch rationale".to_string(),

            actions: vec![mez_agent::AgentAction {
                id: "say-1".to_string(),

                payload: mez_agent::AgentActionPayload::Say {
                    status: if final_turn {
                        mez_agent::SayStatus::Final
                    } else {
                        mez_agent::SayStatus::Progress
                    },
                    text: text.to_string(),
                    content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
                },
            }],
        }),
        provider_transcript_events: Vec::new(),
    }
}

/// Builds a joined-spawn action fixture for scheduler and subagent tests.
fn runtime_spawn_agent_action(id: &str, task_prompt: &str) -> mez_agent::AgentAction {
    mez_agent::AgentAction {
        id: id.to_string(),

        payload: mez_agent::AgentActionPayload::SpawnAgent {
            role: "default".to_string(),
            placement: "new-window".to_string(),
            cooperation_mode: "explore-only".to_string(),
            read_scopes: None,
            write_scopes: None,
            session_mode: None,
            size: None,
            reasoning_effort: None,
            lifetime: mez_agent::SubagentLifetime::Task,
            objective: None,
            task_prompt: task_prompt.to_string(),
        },
    }
}

/// Builds the request fixture used when a provider response was already
/// underway before a mid-turn steering prompt was submitted.
fn runtime_model_request_fixture(turn_id: &str) -> mez_agent::ModelRequest {
    runtime_model_request_fixture_for_agent(turn_id, "agent-%1")
}

/// Builds a request fixture for a selected runtime agent.
fn runtime_model_request_fixture_for_agent(
    turn_id: &str,
    agent_id: &str,
) -> mez_agent::ModelRequest {
    mez_agent::ModelRequest {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        model_capabilities: Default::default(),
        max_input_tokens: None,
        reasoning_effort: None,
        thinking_enabled: None,
        latency_preference: None,
        prompt_cache_retention: None,
        max_output_tokens: None,
        temperature: None,
        stop: None,
        prompt_cache_session_id: None,
        prompt_cache_lineage_id: None,
        turn_id: turn_id.to_string(),
        agent_id: agent_id.to_string(),
        available_mcp_tools: Vec::new(),
        memory_actions_enabled: false,
        issue_actions_enabled: true,
        interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
        allowed_actions: mez_agent::AllowedActionSet::capability_decision(),
        messages: vec![mez_agent::ModelMessage {
            role: mez_agent::ModelMessageRole::User,
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            content: "initial request".to_string(),
        }]
        .into(),
    }
}

/// Carries Runtime Recording Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
struct RuntimeRecordingProvider {
    /// Stores the provider value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    provider: &'static str,
    /// Stores the response value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    response: mez_agent::ModelResponse,
    /// Stores the last request value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    last_request: RefCell<Option<mez_agent::ModelRequest>>,
}

impl ModelProvider for RuntimeRecordingProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        self.provider
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        *self.last_request.borrow_mut() = Some(request.clone());
        if request.interaction_kind == mez_agent::ModelInteractionKind::CapabilityDecision
            && let Some(capability) = runtime_capability_for_response(&self.response)
        {
            return Ok(runtime_capability_response(
                self.provider_id(),
                request,
                capability,
            ));
        }
        Ok(self.response.clone())
    }
}

/// Fails the first two provider requests with output-limit incomplete responses
/// and succeeds after runtime recovery applies both retry stages.
struct RuntimeOutputLimitThenSuccessProvider {
    /// Requests observed by the test provider.
    requests: RefCell<Vec<mez_agent::ModelRequest>>,
}

impl ModelProvider for RuntimeOutputLimitThenSuccessProvider {
    /// Returns the provider id used by the output-limit recovery test.
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }

    /// Returns two output-limit errors, then a successful completion response.
    fn send_request(&self, request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        let mut requests = self.requests.borrow_mut();
        requests.push(request.clone());
        if requests.len() <= 2 {
            return Err(MezError::invalid_state(
                "OpenAI stream returned an incomplete response: max_output_tokens",
            )
            .with_provider_failure_json(r#"{"incomplete_details":{"reason":"max_output_tokens"}}"#)
            .with_provider_output_limit_state(
                mez_agent::ProviderOutputLimitState::new(
                    "runtime-batch",
                    "test",
                    "max_output_tokens",
                    None,
                    "partial safe response",
                    0,
                    1,
                    mez_agent::ModelTokenUsage {
                        input_tokens: 100,
                        output_tokens: 20,
                        reasoning_tokens: 5,
                        cached_input_tokens: Some(10),
                        cache_write_input_tokens: None,
                    },
                    mez_agent::ProviderOutputLimitContinuationDisposition::ContinueVisibleText,
                ),
            ));
        }
        Ok(mez_agent::ModelResponse {
            provider: self.provider_id().to_string(),
            model: request.model.clone(),
            raw_text: "done after compact retry".to_string(),
            usage: mez_agent::ModelTokenUsage {
                input_tokens: 50,
                output_tokens: 5,
                reasoning_tokens: 0,
                cached_input_tokens: Some(5),
                cache_write_input_tokens: None,
            },
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(runtime_complete_batch(request.turn_id.clone())),
            provider_transcript_events: Vec::new(),
        })
    }
}

/// Rejects one oversized request, summarizes its compaction input, and records
/// the compacted retry used by synchronous provider recovery tests.
struct RuntimeContextLimitThenCompactionProvider {
    /// Requests observed by the test provider in dispatch order.
    requests: RefCell<Vec<mez_agent::ModelRequest>>,
}

impl ModelProvider for RuntimeContextLimitThenCompactionProvider {
    /// Returns the provider id used by the context-limit recovery test.
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }

    /// Rejects the original request, completes compaction, then accepts retry.
    fn send_request(&self, request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        let mut requests = self.requests.borrow_mut();
        requests.push(request.clone());
        match requests.len() {
            1 => Err(MezError::invalid_state(
                "OpenAI Responses API returned status 400: context length exceeded",
            )
            .with_provider_failure_json(
                r#"{"status_code":400,"error":{"message":"maximum context length exceeded","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
            )),
            2 => Ok(runtime_test_compaction_response(
                "synchronous model-authored context summary",
            )),
            _ => Ok(mez_agent::ModelResponse {
                provider: self.provider_id().to_string(),
                model: request.model.clone(),
                raw_text: "done after context compaction".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(runtime_complete_batch(request.turn_id.clone())),
                provider_transcript_events: Vec::new(),
            }),
        }
    }
}

/// Records auto-sizing and normal provider requests while returning distinct
/// responses for the internal router and the user-facing turn.
struct RuntimeAutoSizingProvider {
    /// Stores every request sent through the provider.
    requests: RefCell<Vec<mez_agent::ModelRequest>>,
}

impl ModelProvider for RuntimeAutoSizingProvider {
    /// Returns the configured provider id used by the runtime test config.
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }

    /// Returns a structured router decision for auto-sizing requests and a
    /// simple `say` response for the selected model request.
    fn send_request(&self, request: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        self.requests.borrow_mut().push(request.clone());
        if request.interaction_kind == mez_agent::ModelInteractionKind::AutoSizing {
            return Ok(mez_agent::ModelResponse {
                provider: self.provider_id().to_string(),
                model: request.model.clone(),
                raw_text: r#"{"version":1,"size":"large","reasoning_effort":"high","confidence":0.92,"rationale":"multi-file feature work"}"#.to_string(),
                usage: mez_agent::ModelTokenUsage {
                    input_tokens: 90,
                    output_tokens: 10,
                    reasoning_tokens: 3,
                    cached_input_tokens: Some(30),
                    cache_write_input_tokens: None,
                },
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            });
        }
        let mut response = runtime_say_response(&request.turn_id, "auto-sized response", true);
        response.usage = mez_agent::ModelTokenUsage {
            input_tokens: 150,
            output_tokens: 40,
            reasoning_tokens: 12,
            cached_input_tokens: Some(50),
            cache_write_input_tokens: None,
        };
        Ok(response)
    }
}

/// Runs the runtime mcp fixture script operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_mcp_fixture_script(tool_error: bool) -> String {
    let tool_response = if tool_error {
        r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"tool denied"}],"structuredContent":{"status":"denied"},"isError":true}}"#
    } else {
        r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"hello from mcp"}],"structuredContent":{"status":"ok"},"isError":false}}"#
    };
    format!(
        r#"while IFS= read -r line; do
case "$line" in
  *'"method":"initialize"'*)
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fixture","version":"1.0.0"}}}}}}'
;;
  *'"method":"notifications/initialized"'*)
;;
  *'"method":"tools/list"'*)
printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[{{"name":"echo","description":"Echo a message","inputSchema":{{"type":"object","properties":{{"message":{{"type":"string"}}}}}}}}]}}}}'
;;
  *'"method":"tools/call"'*)
printf '%s\n' '{}'
;;
esac
done"#,
        tool_response
    )
}

/// Runs the toml string operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn toml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}

/// Runs the poll until exit operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn poll_until_exit(service: &mut RuntimeSessionService) -> Vec<PaneExitUpdate> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let activity_sequences = tracked_pane_activity_sequences(service);
        let updates = service.poll_pane_processes().unwrap();
        if !updates.is_empty() {
            return updates;
        }
        wait_for_any_tracked_pane_activity_after(
            service,
            activity_sequences,
            Duration::from_millis(10),
        );
        thread::yield_now();
    }
    panic!("pane process did not exit before test timeout");
}

/// Waits until host process metadata reports that the pane primary shell owns
/// the foreground process group.
///
/// # Parameters
/// - `service`: The runtime service whose pane process metadata is queried.
/// - `pane_id`: The pane expected to have an idle foreground shell.
fn wait_until_primary_shell_foreground(service: &mut RuntimeSessionService, pane_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if service.pane_foreground_certified_shell_state(pane_id) == Some(true) {
            return;
        }
        let _ = service.poll_pane_outputs(4096).unwrap();
        wait_for_pane_process_activity(service, pane_id, Duration::from_millis(10));
    }
    panic!("pane primary shell did not become foreground before test timeout");
}

/// Runs the poll until turn state operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn poll_until_turn_state(
    service: &mut RuntimeSessionService,
    turn_id: &str,
    expected_state: AgentTurnState,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let state = service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.state);
        if state == Some(expected_state) {
            return;
        }
        let _ = service.poll_pane_outputs(4096).unwrap();
        wait_for_pane_process_activity(service, "%1", Duration::from_millis(10));
    }
    panic!("agent turn did not reach expected state before test timeout");
}

/// Runs the wait for pane process activity operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_pane_process_activity(
    service: &RuntimeSessionService,
    pane_id: &str,
    timeout: Duration,
) {
    let Some(activity_sequence) = service.pane_processes().output_activity_sequence(pane_id) else {
        let _ = timeout;
        return;
    };
    wait_for_pane_process_activity_after(service, pane_id, Some(activity_sequence), timeout);
}

/// Runs the wait for pane process activity after operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_pane_process_activity_after(
    service: &RuntimeSessionService,
    pane_id: &str,
    activity_sequence: Option<u64>,
    timeout: Duration,
) {
    let Some(activity_sequence) = activity_sequence else {
        let _ = timeout;
        return;
    };
    let _ = service.pane_processes().wait_for_output_activity_after(
        pane_id,
        activity_sequence,
        timeout,
    );
}

/// Waits until one pane remains output-idle for a complete quiet interval.
///
/// Each observed activity edge is drained before the quiet interval restarts,
/// so physical-shell tests return as soon as delayed prompt output settles
/// rather than paying a fixed worst-case delay on every successful run.
fn wait_for_pane_output_quiet_period(
    service: &mut RuntimeSessionService,
    pane_id: &str,
    quiet_interval: Duration,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let sequence = service
            .pane_processes()
            .output_activity_sequence(pane_id)
            .expect("quiet-period pane process should remain tracked");
        let activity = service
            .pane_processes()
            .wait_for_output_activity_after(pane_id, sequence, quiet_interval)
            .unwrap_or(false);
        if !activity {
            return;
        }
        let _ = service.poll_pane_outputs(8192).unwrap();
        assert!(
            Instant::now() < deadline,
            "pane output did not settle before quiet-period timeout"
        );
    }
}

/// Runs the tracked pane activity sequences operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn tracked_pane_activity_sequences(service: &RuntimeSessionService) -> Vec<(String, u64)> {
    service
        .pane_processes()
        .tracked_pane_ids()
        .into_iter()
        .filter_map(|pane_id| {
            service
                .pane_processes()
                .output_activity_sequence(&pane_id)
                .map(|sequence| (pane_id, sequence))
        })
        .collect()
}

/// Runs the wait for any tracked pane activity after operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_any_tracked_pane_activity_after(
    service: &RuntimeSessionService,
    sequences: Vec<(String, u64)>,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    for (pane_id, sequence) in sequences {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        if service
            .pane_processes()
            .wait_for_output_activity_after(&pane_id, sequence, remaining)
            .unwrap_or(false)
        {
            return;
        }
    }
}

/// Builds the synthetic model response used by compaction completion tests.
fn runtime_test_compaction_response(summary: &str) -> mez_agent::ModelResponse {
    mez_agent::ModelResponse {
        provider: "test".to_string(),
        model: "gpt-compact-test".to_string(),
        raw_text: summary.to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Vec::new(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    }
}

/// Runs the real bounded worker and applies its generation-correlated outcome.
/// Only inference is replaced; the engine creates its own private work and
/// typed final proof. A raw synthetic response alone cannot publish a head.
fn complete_runtime_test_compaction(
    service: &mut RuntimeSessionService,
    pane_id: &str,
    summary: &str,
) {
    run_runtime_test_compaction_wave(
        service,
        pane_id,
        Ok(runtime_test_compaction_response(summary)),
    );
}

/// Delivers a deterministic provider outcome to every request in one wave and
/// returns the actual requests for source/retry assertions. No legacy planner
/// or test-only publication algorithm supplies accepted history.
fn run_runtime_test_compaction_wave(
    service: &mut RuntimeSessionService,
    pane_id: &str,
    result: crate::Result<mez_agent::ModelResponse>,
) -> Vec<mez_agent::ModelRequest> {
    let task = service
        .take_pending_agent_compaction_task(pane_id)
        .expect("queued compaction task");
    service.claim_agent_compaction_task_state(pane_id, task.clone());
    let (result, requests) =
        crate::test_support::compaction_source::execute_wave(service, &task, result);
    let event = crate::test_support::compaction_source::model_result_event(
        pane_id,
        task.task_generation,
        result,
    );
    assert!(
        service
            .apply_agent_compaction_transition(event)
            .unwrap()
            .applied
    );
    requests
}

/// Runs the execute runtime send message action operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn execute_runtime_send_message_action(
    content_type: &str,
    payload: &str,
) -> (
    RuntimeSessionService,
    mez_agent::AgentTurnExecution,
    AgentId,
) {
    execute_runtime_send_message_to("agent:agent-%2", content_type, payload)
}

/// Executes a message against an explicit recipient to exercise validation feedback.
fn execute_runtime_send_message_to(
    recipient: &str,
    content_type: &str,
    payload: &str,
) -> (
    RuntimeSessionService,
    mez_agent::AgentTurnExecution,
    AgentId,
) {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let target_agent = AgentId::opaque("agent-%2").unwrap();
    service
        .message_service_mut()
        .ensure_agent_identity(
            SenderIdentity {
                agent_id: target_agent.clone(),
                project_scope: None,
                pane_id: None,
                window_id: None,
                role: Some("worker".to_string()),
                capabilities: Vec::new(),
                objective: None,
            },
            0,
        )
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service.pane_screen_mut("%1").unwrap().feed(b"ready\n");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    // Message delivery and validation scenarios exercise the delivery path, so
    // they run under an approval policy that admits prompting recipients.
    service.set_pane_approval_policy_override("%1", Some(mez_agent::ApprovalPolicy::AutoAllow));
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-message-turn","input":"send local message"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "send message".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "msg-1".to_string(),

                    payload: mez_agent::AgentActionPayload::SendMessage {
                        expect_reply: false,
                        recipient: recipient.to_string(),
                        scope: Some("session".to_string()),
                        content_type: content_type.to_string(),
                        payload: payload.to_string(),
                        correlation_id: None,
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };

    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            ModelProfile {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                model_capabilities: Default::default(),
                reasoning_profile: None,
                latency_preference: None,
                multimodal_required: false,
                provider_options: std::collections::BTreeMap::new(),
                safety_tier: None,
            },
        )
        .unwrap();

    (service, execution, target_agent)
}

/// Dispatches a simple shell action and returns its pane and transaction marker.
///
/// Protocol-invariant tests need a real runtime-owned shell transaction so the
/// strict start-marker bookkeeping is populated the same way it is in normal
/// agent execution.
fn dispatch_protocol_test_shell_action(
    service: &mut RuntimeSessionService,
    primary: &mez_core::ids::ClientId,
    action_id: &str,
) -> (String, String) {
    mark_test_pane_ready(service, "%1");
    service.permission_policy_mut().set_approval_bypass(true);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{{"idempotency_key":"agent-protocol-{action_id}","input":"run a shell command"}}}}"#
        ),
        primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "shell".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: action_id.to_string(),

                    payload: mez_agent::AgentActionPayload::ShellCommand {
                        summary: "Run a command".to_string(),
                        command: "true".to_string(),
                        interactive: false,
                        stateful: false,
                        timeout_ms: None,
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };
    service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    let marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| match &transaction.kind {
            RunningShellTransactionKind::AgentAction {
                action_id: candidate,
            } if candidate == action_id => Some(marker.clone()),
            _ => None,
        })
        .unwrap();
    assert!(service.shell_transaction_requires_start_marker_for_tests(&marker));
    ("%1".to_string(), marker)
}

pub(super) mod actions;
mod agent;
mod config;
mod events;
mod session;
mod terminal;
