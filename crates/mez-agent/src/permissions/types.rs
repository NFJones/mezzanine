//! Permissions Types implementation.
//!
//! This module owns the permissions types boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use std::collections::BTreeMap;

use super::{
    ApprovalPolicy, MezError, PermissionPreset, Result, RuleDecision,
    classification::{
        find_args_are_read_only, git_read_only_args_are_safe, literal_output_args_are_safe,
        remaining_args_are_executable_probes, remaining_args_are_read_paths,
        remaining_args_are_script_then_read_paths, tokenize_single_candidate, uname_args_are_safe,
    },
    rules::{
        builtin_rules, exact_command_sha256, validate_sha256_hex, validate_shell_classification,
    },
};

// Permission data types, approval stores, and queues.

/// Defines the DEFAULT COMMAND SHELL CLASSIFICATION const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub const DEFAULT_COMMAND_SHELL_CLASSIFICATION: &str = "unix-like";

/// Selects the shell grammar used for deterministic command analysis.
///
/// Permission callers derive this value from the same pane shell
/// classification used to render and execute the command. Unknown Unix shell
/// classifications retain the conservative POSIX-compatible baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandShellDialect {
    /// POSIX-family command syntax used by sh, Bash, Zsh, and unknown Unix
    /// shells unless stronger identity evidence is available.
    Posix,
    /// Fish command syntax, restricted to the safely classifiable
    /// simple-command subset.
    Fish,
}

impl CommandShellDialect {
    /// Derives a permission grammar from one live shell classification.
    pub fn from_shell_classification(shell_classification: &str) -> Self {
        if shell_classification.eq_ignore_ascii_case("fish")
            || shell_classification
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("fish-"))
        {
            Self::Fish
        } else {
            Self::Posix
        }
    }
}

/// Carries Permission Authority Change state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAuthorityChange {
    /// Represents the Narrowing case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Narrowing,
    /// Represents the No Change case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    NoChange,
    /// Represents the Broadening case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Broadening,
}

/// Carries Rule Match state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleMatch {
    /// Represents the Prefix case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Prefix,
    /// Represents the Exact case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Exact,
    /// Represents the Exact Sha256 case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ExactSha256 {
        /// Stores the digest hex value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        digest_hex: String,
        /// Stores the shell classification value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        shell_classification: String,
    },
}

/// Carries Command Rule Scope state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRuleScope {
    /// Represents the Built In case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    BuiltIn,
    /// Represents the Session case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Session,
    /// Represents the Project case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Project,
    /// Represents the User case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    User,
    /// Represents the Managed case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Managed,
}

/// Carries Argument Policy state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentPolicy {
    /// Represents the None case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    None,
    /// Represents the Executable Probe case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ExecutableProbe {
        /// Stores the allowed options value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        allowed_options: Vec<String>,
    },
    /// Represents the Uname Probe case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    UnameProbe,
    /// Represents the Literal Output case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    LiteralOutput,
    /// Represents the Read Paths case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ReadPaths {
        /// Stores the allowed options value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        allowed_options: Vec<String>,
    },
    /// Represents the Script Then Read Paths case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ScriptThenReadPaths {
        /// Stores the allowed options value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        allowed_options: Vec<String>,
    },
    /// Represents the Find Read Only case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    FindReadOnly,
    /// Represents the Git Read Only case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    GitReadOnly {
        /// Stores the subcommand value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        subcommand: String,
    },
}

/// States whether a command rule declares every sandbox-relevant effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EffectCompleteness {
    /// Omitted effects remain unknown and must not narrow maximum authority.
    Unknown,
    /// Every supported effect is declared explicitly.
    Complete,
}

/// Backend-neutral resource requirements declared by one command rule.
///
/// These values describe requirements only. They may narrow a separately
/// configured maximum authority, but they never grant filesystem, network,
/// credential, or process-control authority.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeclaredCommandEffects {
    /// Whether omitted effects may be interpreted as absent.
    pub completeness: EffectCompleteness,
    /// Paths the matching command requires for read access.
    pub read_scopes: Vec<String>,
    /// Paths the matching command requires for write access.
    pub write_scopes: Vec<String>,
    /// Whether the command requires network access, when known.
    pub network: Option<bool>,
    /// Whether the command requires credential access, when known.
    pub credentials: Option<bool>,
    /// Whether the command requires host process control, when known.
    pub process_control: Option<bool>,
}

/// Structured permission result for one shell AST candidate.
///
/// The candidate keeps the original command fragment, the authorization
/// decision reached for that fragment, stable configured rule identities, and
/// the resource effects computed during the same policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateEvaluation {
    /// Original shell candidate extracted from the policy command.
    pub command: String,
    /// Authorization decision before command-wide approval-policy adjustment.
    pub decision: RuleDecision,
    /// Stable identities of configured rules that participated in matching.
    pub matched_rule_ids: Vec<String>,
    /// Merged classified and declared resource effects for this candidate.
    pub effects: EffectiveCommandEffects,
    /// Explicit complete confinement effects declared by configured allow rules.
    ///
    /// Classifier observations never populate this field and therefore cannot
    /// become an authoritative mount manifest.
    pub confinement_effects: Option<EffectiveCommandEffects>,
    /// Whether explicit confinement effects are complete enough to narrow authority.
    pub completeness: EffectCompleteness,
}

/// One command-wide permission evaluation shared by authorization and sandbox
/// compilation.
///
/// Callers must retain this value rather than rematching the command later.
/// Approvals and bypass may change `decision`, but must not mutate candidates,
/// matched rule identities, effects, or completeness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionEvaluation {
    /// Effective command-wide authorization decision.
    pub decision: RuleDecision,
    /// Runtime search effect evaluated by this policy command, when present.
    /// The plan describes the effect; it does not by itself grant approval.
    pub search_plan: Option<Box<crate::search::SearchExecutionPlan>>,
    /// Ordered shell candidates extracted from the original policy command.
    pub candidates: Vec<CandidateEvaluation>,
    /// Sorted, deduplicated stable rule identities across all candidates.
    pub matched_rule_ids: Vec<String>,
    /// Union of known resource effects across all candidates.
    pub effects: EffectiveCommandEffects,
    /// Union of explicit complete confinement effects across all candidates.
    ///
    /// This is present only when every candidate is authorized by configured
    /// allow rules carrying complete declared effects.
    pub confinement_effects: Option<EffectiveCommandEffects>,
    /// Complete only when every candidate has explicit complete confinement effects.
    pub completeness: EffectCompleteness,
}

/// Carries Command Rule state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRule {
    /// Optional stable configured identity for this command rule.
    pub id: Option<String>,
    /// Stores the pattern value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pattern: Vec<String>,
    /// Stores the decision value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub decision: RuleDecision,
    /// Stores the rule match value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub rule_match: RuleMatch,
    /// Stores the argument policy value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub argument_policy: ArgumentPolicy,
    /// Stores the scope value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub scope: CommandRuleScope,
    /// Stores the justification value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub justification: Option<String>,
    /// Optional backend-neutral resource requirements for this rule.
    pub declared_effects: Option<DeclaredCommandEffects>,
}

impl CommandRule {
    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn new(
        pattern: impl IntoIterator<Item = impl Into<String>>,
        decision: RuleDecision,
        rule_match: RuleMatch,
    ) -> Result<Self> {
        let pattern = pattern.into_iter().map(Into::into).collect::<Vec<_>>();
        if pattern.is_empty() {
            return Err(MezError::invalid_args(
                "command prefix rule pattern must not be empty",
            ));
        }
        Ok(Self {
            id: None,
            pattern,
            decision,
            rule_match,
            argument_policy: ArgumentPolicy::None,
            scope: CommandRuleScope::Managed,
            justification: None,
            declared_effects: None,
        })
    }

    /// Runs the new exact sha256 operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn new_exact_sha256(
        normalized_command_text: &str,
        shell_classification: impl Into<String>,
        decision: RuleDecision,
    ) -> Result<Self> {
        let shell_classification = shell_classification.into();
        validate_shell_classification(&shell_classification)?;
        let digest_hex = exact_command_sha256(&shell_classification, normalized_command_text);
        Self::from_exact_sha256_digest(digest_hex, shell_classification, decision)
    }

    /// Runs the from exact sha256 digest operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn from_exact_sha256_digest(
        digest_hex: impl Into<String>,
        shell_classification: impl Into<String>,
        decision: RuleDecision,
    ) -> Result<Self> {
        let digest_hex = digest_hex.into();
        let shell_classification = shell_classification.into();
        validate_sha256_hex(&digest_hex)?;
        validate_shell_classification(&shell_classification)?;
        Ok(Self {
            id: None,
            pattern: vec![digest_hex.clone()],
            decision,
            rule_match: RuleMatch::ExactSha256 {
                digest_hex,
                shell_classification,
            },
            argument_policy: ArgumentPolicy::None,
            scope: CommandRuleScope::Managed,
            justification: None,
            declared_effects: None,
        })
    }

    /// Runs the with argument policy operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn with_argument_policy(mut self, argument_policy: ArgumentPolicy) -> Self {
        self.argument_policy = argument_policy;
        self
    }

    /// Runs the with scope operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn with_scope(mut self, scope: CommandRuleScope) -> Self {
        self.scope = scope;
        self
    }

    /// Runs the with justification operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn with_justification(mut self, justification: impl Into<String>) -> Self {
        self.justification = Some(justification.into());
        self
    }

    /// Attaches one stable configured identity to this rule.
    pub fn with_id(mut self, id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(MezError::invalid_args(
                "command rule id must be 1-128 ASCII characters [A-Za-z0-9_.-]",
            ));
        }
        self.id = Some(id);
        Ok(self)
    }

    /// Attaches validated resource requirements to an allow rule.
    pub fn with_declared_effects(mut self, effects: DeclaredCommandEffects) -> Result<Self> {
        if self.decision != RuleDecision::Allow {
            return Err(MezError::invalid_args(
                "declared command effects are accepted only on allow rules",
            ));
        }
        for path in effects.read_scopes.iter().chain(&effects.write_scopes) {
            if path.is_empty() || path.contains('\0') {
                return Err(MezError::invalid_args(
                    "declared command effect scopes must be non-empty and contain no NUL bytes",
                ));
            }
        }
        if effects.completeness == EffectCompleteness::Complete
            && (effects.network.is_none()
                || effects.credentials.is_none()
                || effects.process_control.is_none())
        {
            return Err(MezError::invalid_args(
                "complete declared command effects require network, credentials, and process_control",
            ));
        }
        self.declared_effects = Some(effects);
        Ok(self)
    }

    /// Runs the matches operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn matches(&self, tokens: &[String], scopes: Option<&PathScopes>) -> bool {
        match self.rule_match {
            RuleMatch::Prefix => {
                tokens.starts_with(&self.pattern)
                    && (self.decision != RuleDecision::Allow
                        || self.scope != CommandRuleScope::BuiltIn
                        || self.arguments_match(&tokens[self.pattern.len()..], scopes))
            }
            RuleMatch::Exact => tokens == self.pattern,
            RuleMatch::ExactSha256 { .. } => false,
        }
    }

    /// Runs the exact sha256 matches operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn exact_sha256_matches(
        &self,
        digest_hex: &str,
        shell_classification: &str,
    ) -> bool {
        match &self.rule_match {
            RuleMatch::ExactSha256 {
                digest_hex: expected_digest,
                shell_classification: expected_classification,
            } => expected_digest == digest_hex && expected_classification == shell_classification,
            RuleMatch::Prefix | RuleMatch::Exact => false,
        }
    }

    /// Runs the arguments match operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn arguments_match(
        &self,
        remaining: &[String],
        scopes: Option<&PathScopes>,
    ) -> bool {
        match &self.argument_policy {
            ArgumentPolicy::None => remaining.is_empty(),
            ArgumentPolicy::ExecutableProbe { allowed_options } => {
                remaining_args_are_executable_probes(remaining, allowed_options)
            }
            ArgumentPolicy::UnameProbe => uname_args_are_safe(remaining),
            ArgumentPolicy::LiteralOutput => literal_output_args_are_safe(remaining),
            ArgumentPolicy::ReadPaths { allowed_options } => {
                remaining_args_are_read_paths(remaining, allowed_options, scopes)
            }
            ArgumentPolicy::ScriptThenReadPaths { allowed_options } => {
                remaining_args_are_script_then_read_paths(remaining, allowed_options, scopes)
            }
            ArgumentPolicy::FindReadOnly => find_args_are_read_only(remaining, scopes),
            ArgumentPolicy::GitReadOnly { subcommand } => {
                git_read_only_args_are_safe(subcommand, remaining, scopes)
            }
        }
    }
}

/// Carries Permission Policy state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct PermissionPolicy {
    /// Stores the preset value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub preset: PermissionPreset,
    /// Stores the approval policy value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub approval_policy: ApprovalPolicy,
    /// Stores the rules value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) rules: Vec<CommandRule>,
    /// Stores the approval bypass value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) approval_bypass: bool,
    /// Stores the trusted directories value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub trusted_directories: Vec<String>,
}

impl Default for PermissionPolicy {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            preset: PermissionPreset::ReadOnly,
            approval_policy: ApprovalPolicy::Ask,
            rules: builtin_rules(),
            approval_bypass: false,
            trusted_directories: Vec::new(),
        }
    }
}

/// Carries Approval Scope state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalScope {
    /// Represents the Session case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Session,
    /// Represents the Global case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Global,
}

/// Carries Approval Decision state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Represents the Approve case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Approve,
    /// Represents the Disapprove case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Disapprove,
    /// Represents the Redirect case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Redirect,
}

/// Carries Approval Grant state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalGrant {
    /// Stores the id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub id: String,
    /// Stores the command prefix value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub command_prefix: Vec<String>,
    /// Stores the scope value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub scope: ApprovalScope,
    /// Stores the decision value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub decision: ApprovalDecision,
}

/// Carries Session Approval Store state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct SessionApprovalStore {
    /// Stores the next id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) next_id: u64,
    /// Stores the grants value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) grants: BTreeMap<String, ApprovalGrant>,
}

/// Carries Blocked Approval State state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedApprovalState {
    /// Represents the Pending case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Pending,
    /// Represents the Approved case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Approved,
    /// Represents the Disapproved case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Disapproved,
    /// Represents the Redirected case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Redirected,
    /// The unissued proposal was superseded without a user decision.
    Cancelled,
}

/// Carries Blocked Approval Request state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedApprovalRequest {
    /// Stores the id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub id: String,
    /// Stores the requesting agent id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub requesting_agent_id: String,
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pane_id: String,
    /// Stores the parent agent chain value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub parent_agent_chain: Vec<String>,
    /// Stores the action kind value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub action_kind: String,
    /// Stores the action summary value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub action_summary: String,
    /// Stores the declared effects value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub declared_effects: Vec<String>,
    /// Stores the matched rules value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub matched_rules: Vec<String>,
    /// Stores the read scopes value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub read_scopes: Vec<String>,
    /// Stores the write scopes value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub write_scopes: Vec<String>,
    /// Stores the cooperation mode value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub cooperation_mode: Option<String>,
    /// Stores the created at unix seconds value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub created_at_unix_seconds: Option<u64>,
    /// Stores the decided at unix seconds value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub decided_at_unix_seconds: Option<u64>,
    /// Stores the decided by client id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub decided_by_client_id: Option<String>,
    /// Stores the state value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub state: BlockedApprovalState,
    /// Stores the decision value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub decision: Option<ApprovalDecision>,
    /// Stores the redirect instruction value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub redirect_instruction: Option<String>,
}

/// Carries Blocked Approval Queue state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct BlockedApprovalQueue {
    /// Stores the next id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) next_id: u64,
    /// Stores the requests value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) requests: BTreeMap<String, BlockedApprovalRequest>,
}

/// Carries Command Rule Store state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandRuleStore {
    /// Stores the rules value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) rules: Vec<CommandRule>,
}

/// Carries Path Resolution Status state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathResolutionStatus {
    /// Paths were observed and canonicalized through the pane shell.
    ShellResolved,
    /// Paths were observed and canonicalized directly from host process and
    /// filesystem metadata without executing a pane-shell command.
    HostResolved,
    /// Paths are lexical or otherwise not trusted for security decisions.
    Unresolved,
}

/// Describes how one canonical path was observed by a trusted resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedPathKind {
    /// The complete requested path existed when it was canonicalized.
    Existing,
    /// The requested path did not exist, so its nearest existing parent was
    /// canonicalized and the remaining path components were preserved.
    CreateTarget,
}

/// Trusted filesystem object kind observed while resolving one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedPathObjectKind {
    /// The legacy caller supplied canonical text without object metadata.
    Unknown,
    /// The enforcement object is a regular file.
    File,
    /// The enforcement object is a directory.
    Directory,
    /// The enforcement object is a Unix-domain socket.
    UnixSocket,
    /// The enforcement object exists but is another filesystem object kind.
    Other,
}

/// Trusted canonical evidence for one path requested from a resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPathEvidence {
    /// Canonical absolute path corresponding to the requested path.
    pub canonical_path: String,
    /// Whether the complete target existed during resolution.
    pub kind: ResolvedPathKind,
    /// Canonical nearest existing parent observed during resolution.
    pub nearest_existing_parent: String,
    /// Kind of the canonical target, or of the nearest existing parent for a
    /// create target.
    pub object_kind: ResolvedPathObjectKind,
}

/// Carries Path Scopes state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathScopes {
    /// Trusted current directory used to resolve relative paths.
    pub current_directory: String,
    /// Canonical read scopes active for the agent or subagent.
    pub read_scopes: Vec<String>,
    /// Canonical write scopes active for the agent or subagent.
    pub write_scopes: Vec<String>,
    /// Canonical resolver evidence keyed by requested path or normalized path.
    pub path_evidence: BTreeMap<String, ResolvedPathEvidence>,
    /// Trusted resolution source for this scope set.
    pub resolution_status: PathResolutionStatus,
}

impl PathScopes {
    /// Builds validated path authority from pane-shell canonicalization output.
    ///
    /// The current directory, scopes, and canonical mapping values must be
    /// absolute canonical paths. Lexical `.` and `..` components are rejected
    /// so callers cannot label unresolved path text as trusted authority.
    pub fn try_shell_resolved(
        current_directory: impl Into<String>,
        read_scopes: Vec<String>,
        write_scopes: Vec<String>,
        canonical_paths: BTreeMap<String, String>,
    ) -> Result<Self> {
        let path_evidence = canonical_paths
            .into_iter()
            .map(|(requested, canonical_path)| {
                let evidence = ResolvedPathEvidence {
                    nearest_existing_parent: canonical_path.clone(),
                    canonical_path,
                    kind: ResolvedPathKind::Existing,
                    object_kind: ResolvedPathObjectKind::Unknown,
                };
                (requested, evidence)
            })
            .collect();
        Self::try_shell_resolved_with_evidence(
            current_directory,
            read_scopes,
            write_scopes,
            path_evidence,
        )
    }

    /// Builds validated path authority from detailed pane-shell evidence.
    pub fn try_shell_resolved_with_evidence(
        current_directory: impl Into<String>,
        read_scopes: Vec<String>,
        write_scopes: Vec<String>,
        path_evidence: BTreeMap<String, ResolvedPathEvidence>,
    ) -> Result<Self> {
        Self::try_resolved_with_evidence(
            current_directory,
            read_scopes,
            write_scopes,
            path_evidence,
            PathResolutionStatus::ShellResolved,
        )
    }

    /// Builds validated path authority from direct host filesystem evidence.
    pub fn try_host_resolved_with_evidence(
        current_directory: impl Into<String>,
        read_scopes: Vec<String>,
        write_scopes: Vec<String>,
        path_evidence: BTreeMap<String, ResolvedPathEvidence>,
    ) -> Result<Self> {
        Self::try_resolved_with_evidence(
            current_directory,
            read_scopes,
            write_scopes,
            path_evidence,
            PathResolutionStatus::HostResolved,
        )
    }

    /// Validates canonical authority and records its trusted evidence source.
    fn try_resolved_with_evidence(
        current_directory: impl Into<String>,
        read_scopes: Vec<String>,
        write_scopes: Vec<String>,
        path_evidence: BTreeMap<String, ResolvedPathEvidence>,
        resolution_status: PathResolutionStatus,
    ) -> Result<Self> {
        let current_directory = current_directory.into();
        validate_canonical_authority_path(&current_directory, "current directory")?;
        for scope in read_scopes.iter().chain(&write_scopes) {
            validate_canonical_authority_path(scope, "path scope")?;
        }
        for (requested, evidence) in &path_evidence {
            if requested.is_empty() || requested.contains('\0') {
                return Err(MezError::invalid_args(
                    "requested path mappings must be non-empty and contain no NUL bytes",
                ));
            }
            validate_canonical_authority_path(&evidence.canonical_path, "canonical path mapping")?;
            validate_canonical_authority_path(
                &evidence.nearest_existing_parent,
                "nearest existing parent",
            )?;
            if !std::path::Path::new(&evidence.canonical_path)
                .starts_with(&evidence.nearest_existing_parent)
            {
                return Err(MezError::invalid_args(
                    "canonical path mapping must stay below its nearest existing parent",
                ));
            }
            if evidence.kind == ResolvedPathKind::Existing
                && evidence.canonical_path != evidence.nearest_existing_parent
            {
                return Err(MezError::invalid_args(
                    "existing path evidence must identify the target as its existing parent",
                ));
            }
        }

        let write_scopes = normalize_authority_paths(write_scopes);
        let read_scopes = normalize_authority_paths(
            read_scopes
                .into_iter()
                .chain(write_scopes.iter().cloned())
                .collect(),
        );
        Ok(Self {
            current_directory,
            read_scopes,
            write_scopes,
            path_evidence,
            resolution_status,
        })
    }

    /// Builds a scope set that must fail closed for scoped security checks.
    pub fn unresolved(
        current_directory: impl Into<String>,
        read_scopes: Vec<String>,
        write_scopes: Vec<String>,
    ) -> Self {
        Self {
            current_directory: current_directory.into(),
            read_scopes,
            write_scopes,
            path_evidence: BTreeMap::new(),
            resolution_status: PathResolutionStatus::Unresolved,
        }
    }

    /// Intersects this maximum authority with requested child authority.
    ///
    /// The result can only preserve or narrow access. Both operands must be
    /// trusted resolver results; unresolved operands fail closed.
    pub fn intersection(&self, requested: &Self) -> Result<Self> {
        if self.resolution_status == PathResolutionStatus::Unresolved
            || requested.resolution_status == PathResolutionStatus::Unresolved
        {
            return Err(MezError::conflict(
                "path authority intersection requires trusted resolved operands",
            ));
        }

        let read_scopes = intersect_authority_paths(&self.read_scopes, &requested.read_scopes);
        let write_scopes = intersect_authority_paths(&self.write_scopes, &requested.write_scopes);
        let mut path_evidence = self.path_evidence.clone();
        path_evidence.extend(requested.path_evidence.clone());
        let resolution_status = if self.resolution_status == PathResolutionStatus::HostResolved
            || requested.resolution_status == PathResolutionStatus::HostResolved
        {
            PathResolutionStatus::HostResolved
        } else {
            PathResolutionStatus::ShellResolved
        };
        Self::try_resolved_with_evidence(
            requested.current_directory.clone(),
            read_scopes,
            write_scopes,
            path_evidence,
            resolution_status,
        )
    }
}

/// Validates one path that is claimed to be trusted canonical evidence.
fn validate_canonical_authority_path(path: &str, label: &str) -> Result<()> {
    let parsed = std::path::Path::new(path);
    if path.is_empty() || path.contains('\0') || !parsed.is_absolute() {
        return Err(MezError::invalid_args(format!(
            "{label} must be a non-empty absolute canonical path"
        )));
    }
    if parsed.components().any(|component| {
        matches!(
            component,
            std::path::Component::CurDir
                | std::path::Component::ParentDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Err(MezError::invalid_args(format!(
            "{label} must not contain lexical traversal components"
        )));
    }
    Ok(())
}

/// Sorts, deduplicates, and removes paths already covered by a parent path.
fn normalize_authority_paths(mut paths: Vec<String>) -> Vec<String> {
    paths.sort();
    paths.dedup();
    let mut normalized: Vec<String> = Vec::new();
    for path in paths {
        if normalized
            .iter()
            .any(|parent| std::path::Path::new(&path).starts_with(parent))
        {
            continue;
        }
        normalized.push(path);
    }
    normalized
}

/// Computes the canonical overlap between maximum and requested path sets.
fn intersect_authority_paths(maximum: &[String], requested: &[String]) -> Vec<String> {
    let mut intersections = Vec::new();
    for requested_path in requested {
        for maximum_path in maximum {
            if std::path::Path::new(requested_path).starts_with(maximum_path) {
                intersections.push(requested_path.clone());
            } else if std::path::Path::new(maximum_path).starts_with(requested_path) {
                intersections.push(maximum_path.clone());
            }
        }
    }
    normalize_authority_paths(intersections)
}

/// Carries Effective Command Effects state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCommandEffects {
    /// Stores the reads value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub reads: Vec<String>,
    /// Stores the writes value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub writes: Vec<String>,
    /// Stores the creates value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub creates: Vec<String>,
    /// Stores the deletes value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub deletes: Vec<String>,
    /// Stores the touches value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub touches: Vec<String>,
    /// Stores the network value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub network: bool,
    /// Stores the credentials value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub credentials: bool,
    /// Stores the process control value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub process_control: bool,
    /// Stores the destructive value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub destructive: bool,
    /// Stores the privilege change value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub privilege_change: bool,
    /// Stores the unknown value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub unknown: bool,
}

impl Default for SessionApprovalStore {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            next_id: 1,
            grants: BTreeMap::new(),
        }
    }
}

impl SessionApprovalStore {
    /// Runs the decide prefix operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn decide_prefix(
        &mut self,
        prefix: impl IntoIterator<Item = impl Into<String>>,
        scope: ApprovalScope,
        decision: ApprovalDecision,
    ) -> Result<String> {
        let command_prefix = prefix.into_iter().map(Into::into).collect::<Vec<_>>();
        if command_prefix.is_empty() {
            return Err(MezError::invalid_args(
                "approval command prefix must not be empty",
            ));
        }
        let id = format!("ap{}", self.next_id);
        self.next_id += 1;
        self.grants.insert(
            id.clone(),
            ApprovalGrant {
                id: id.clone(),
                command_prefix,
                scope,
                decision,
            },
        );
        Ok(id)
    }

    /// Runs the evaluate operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn evaluate(&self, command: &str) -> Option<ApprovalDecision> {
        let tokens = tokenize_single_candidate(command)?;
        self.grants
            .values()
            .filter(|grant| tokens.starts_with(&grant.command_prefix))
            .max_by_key(|grant| grant.command_prefix.len())
            .map(|grant| grant.decision)
    }

    /// Runs the grants operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn grants(&self) -> impl Iterator<Item = &ApprovalGrant> {
        self.grants.values()
    }
}
