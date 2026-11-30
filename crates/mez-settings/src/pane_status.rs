//! Typed pane-status configuration and semantic identities.
//!
//! This module owns the pure pane-status vocabulary: typed fields, rails, pill
//! definitions, semantic identities and the preset tables that expand them.
//! Row fitting, overflow menus, subprocess providers and command dispatch stay
//! with the product renderers, which resolve these typed values into mux-owned
//! frame segments and retain the width/priority metadata for later layout.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use mez_core::ids::PaneId;

pub use mez_mux::render::PaneStatusOverflowPolicy;

/// Default timeout for one status pill command execution.
pub const DEFAULT_STATUS_PILL_TIMEOUT_MS: u64 = 750;
/// Default maximum number of Unicode scalar values retained from command output.
pub const DEFAULT_STATUS_PILL_MAX_OUTPUT_CHARS: usize = 32;

/// Default title-side pane frame template.
pub const DEFAULT_PANE_FRAME_TEMPLATE: &str = "#{pane.index} #{pane.title}";
/// Default pane frame visible fields, in composition order.
pub const DEFAULT_PANE_FRAME_VISIBLE_FIELDS: &[&str] = &[
    "pane.index",
    "pane.title",
    "pane.progress",
    "pane.status",
    "pane.id",
    "history.position",
    "pane.status",
    "agent.model",
    "agent.reasoning",
    "agent.thinking",
    "agent.planning",
    "agent.routing",
    "agent.name",
    "agent.context_usage",
    "agent.status",
    "policy.mode",
];
/// Default window-group frame template.
pub const DEFAULT_WINDOW_FRAME_TEMPLATE: &str = "#{window.list}";
/// Default right-aligned window frame status template.
pub const DEFAULT_WINDOW_FRAME_RIGHT_STATUS_TEMPLATE: &str = "#{iroh.status} #{pane.pwd} #{button:-|terminal|split-window -h} #{button:+|terminal|split-window} #{button:□|terminal|new-window} #{button:⊕|terminal|new-group} #{button:λ|terminal|agent-shell} #{system.uptime} #{datetime.local}";
/// Default window frame visible fields, in composition order.
pub const DEFAULT_WINDOW_FRAME_VISIBLE_FIELDS: &[&str] = &[
    "window.list",
    "window.index",
    "window.name",
    "window.id",
    "pane.index",
    "pane.title",
    "pane.id",
    "window.pane_count",
    "window.buttons",
    "pane.pwd",
    "system.uptime",
    "datetime.local",
    "iroh.status",
];

/// Clickable pane-frame agent status fields that expose selectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneAgentStatusField {
    /// Active provider model shown in the pane-frame status pills.
    Model,
    /// Active reasoning profile or effort shown in the pane-frame status pills.
    Reasoning,
    /// Provider thinking-mode state shown in the pane-frame status pills.
    Thinking,
    /// Pane-local plan-only mode shown in the pane-frame status pills.
    Planning,
    /// Pane-local routing state shown in the pane-frame status pills.
    Routing,
    /// Active approval mode shown in the pane-frame status pills.
    ApprovalPolicy,
    /// Active latency preference shown in the pane-frame status pills.
    Latency,
    /// Active model preset shown in the pane-frame status pills.
    Preset,
    /// Configured pane-status entries shown by the pane-settings selector.
    Settings,
}

/// Default title-adjacent pane status rail.
pub const DEFAULT_PANE_FRAME_LEFT_STATUS_TEMPLATE: &str = "#{pane.progress}";

/// Default right-aligned pane status rail for new configurations.
pub const DEFAULT_PANE_FRAME_RIGHT_STATUS_TEMPLATE: &str = "#{pane.pwd} #{agent.model} #{agent.reasoning} #{agent.thinking} #{agent.planning} #{agent.routing} #{agent.latency} #{policy.mode} #{agent.context_usage} #{agent.status} #{history.position}";

/// Optional unresolved palette names applied to a named frame pill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct FramePillColorOverrides {
    /// Palette name used to replace the semantic foreground channel.
    pub foreground: Option<String>,
    /// Palette name used to replace the semantic background channel.
    pub background: Option<String>,
}

/// Named pane-status compositions expanded before explicit frame overrides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PaneStatusPreset {
    /// Preserve the established pane status composition.
    #[default]
    Standard,
    /// Retain pane identity, activity, and scrollback state with minimal controls.
    Minimal,
    /// Show full agent controls on focused panes and compact status on inactive panes.
    AgentFocused,
    /// Expose every supported built-in agent control through named pills.
    FullControls,
}

impl PaneStatusPreset {
    /// Parses one public preset name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "standard" => Some(Self::Standard),
            "minimal" => Some(Self::Minimal),
            "agent-focused" => Some(Self::AgentFocused),
            "full-controls" => Some(Self::FullControls),
            _ => None,
        }
    }

    /// Returns the canonical public preset name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Minimal => "minimal",
            Self::AgentFocused => "agent-focused",
            Self::FullControls => "full-controls",
        }
    }

    /// Expands this preset into typed defaults before user overrides are applied.
    pub fn defaults(self) -> PaneStatusConfig {
        let mut config = PaneStatusConfig {
            preset: self,
            left_status: DEFAULT_PANE_FRAME_LEFT_STATUS_TEMPLATE.to_string(),
            right_status: DEFAULT_PANE_FRAME_RIGHT_STATUS_TEMPLATE.to_string(),
            overflow: PaneStatusOverflowPolicy::Menu,
            title_min_width: 8,
            pills: BTreeMap::new(),
        };
        match self {
            Self::Standard => {}
            Self::Minimal => {
                config.right_status = "#{pane.pwd} #{agent.status} #{history.position}".to_string();
            }
            Self::AgentFocused => {
                config.right_status = "#{pane.pwd} #{pill.model} #{pill.reasoning} #{pill.thinking} #{pill.planning} #{pill.routing} #{pill.latency} #{pill.preset} #{pill.policy} #{pill.status} #{pill.inactive} #{history.position}".to_string();
                for (name, field) in [
                    ("model", PaneStatusField::AgentModel),
                    ("reasoning", PaneStatusField::AgentReasoning),
                    ("thinking", PaneStatusField::AgentThinking),
                    ("planning", PaneStatusField::AgentPlanning),
                    ("routing", PaneStatusField::AgentRouting),
                    ("latency", PaneStatusField::AgentLatency),
                    ("preset", PaneStatusField::AgentPreset),
                    ("policy", PaneStatusField::PolicyMode),
                ] {
                    config.pills.insert(
                        name.to_string(),
                        preset_pill(field, &[PaneStatusCondition::Focused]),
                    );
                }
                config.pills.insert(
                    "status".to_string(),
                    preset_pill(
                        PaneStatusField::AgentStatus,
                        &[PaneStatusCondition::Focused],
                    ),
                );
                let mut inactive = preset_pill(
                    PaneStatusField::AgentStatus,
                    &[PaneStatusCondition::Unfocused],
                );
                inactive.format = PaneStatusFormat::Short;
                inactive.priority = 90;
                config.pills.insert("inactive".to_string(), inactive);
            }
            Self::FullControls => {
                config.right_status = "#{pane.pwd} #{pill.model} #{pill.reasoning} #{pill.thinking} #{pill.planning} #{pill.routing} #{pill.latency} #{pill.preset} #{pill.policy} #{agent.context_usage} #{agent.status} #{history.position}".to_string();
                for (name, field) in [
                    ("model", PaneStatusField::AgentModel),
                    ("reasoning", PaneStatusField::AgentReasoning),
                    ("thinking", PaneStatusField::AgentThinking),
                    ("planning", PaneStatusField::AgentPlanning),
                    ("routing", PaneStatusField::AgentRouting),
                    ("latency", PaneStatusField::AgentLatency),
                    ("preset", PaneStatusField::AgentPreset),
                    ("policy", PaneStatusField::PolicyMode),
                ] {
                    config
                        .pills
                        .insert(name.to_string(), preset_pill(field, &[]));
                }
            }
        }
        config
    }
}

fn preset_pill(
    field: PaneStatusField,
    additional_conditions: &[PaneStatusCondition],
) -> PaneStatusPillDefinition {
    let mut definition = PaneStatusPillDefinition::builtin(field);
    for condition in additional_conditions {
        if !definition.when.contains(condition) {
            definition.when.push(*condition);
        }
    }
    definition
}

/// One built-in pane-scoped status value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneStatusField {
    /// Stable pane identity.
    PaneIdentity,
    /// Determinate terminal progress.
    PaneProgress,
    /// Pane working directory.
    PaneWorkingDirectory,
    /// Harness-owned pane state.
    PaneStatus,
    /// Scrollback position.
    HistoryPosition,
    /// Active agent model.
    AgentModel,
    /// Active reasoning setting.
    AgentReasoning,
    /// Provider thinking mode.
    AgentThinking,
    /// Pane planning-only mode.
    AgentPlanning,
    /// Pane routing mode.
    AgentRouting,
    /// Latency preference.
    AgentLatency,
    /// Active model preset.
    AgentPreset,
    /// Human-readable agent name.
    AgentName,
    /// Context usage.
    AgentContextUsage,
    /// Agent lifecycle status.
    AgentStatus,
    /// Effective approval policy.
    PolicyMode,
    /// Cached value produced by a configured pane-scoped command provider.
    Provider,
}

impl PaneStatusField {
    /// Parses one public pane-status field name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pane.id" => Some(Self::PaneIdentity),
            "pane.progress" => Some(Self::PaneProgress),
            "pane.pwd" => Some(Self::PaneWorkingDirectory),
            "pane.status" => Some(Self::PaneStatus),
            "history.position" => Some(Self::HistoryPosition),
            "agent.model" => Some(Self::AgentModel),
            "agent.reasoning" => Some(Self::AgentReasoning),
            "agent.thinking" => Some(Self::AgentThinking),
            "agent.planning" => Some(Self::AgentPlanning),
            "agent.routing" => Some(Self::AgentRouting),
            "agent.latency" => Some(Self::AgentLatency),
            "agent.preset" => Some(Self::AgentPreset),
            "agent.name" => Some(Self::AgentName),
            "agent.context_usage" => Some(Self::AgentContextUsage),
            "agent.status" => Some(Self::AgentStatus),
            "policy.mode" => Some(Self::PolicyMode),
            _ => None,
        }
    }

    /// Returns the canonical public field name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PaneIdentity => "pane.id",
            Self::PaneProgress => "pane.progress",
            Self::PaneWorkingDirectory => "pane.pwd",
            Self::PaneStatus => "pane.status",
            Self::HistoryPosition => "history.position",
            Self::AgentModel => "agent.model",
            Self::AgentReasoning => "agent.reasoning",
            Self::AgentThinking => "agent.thinking",
            Self::AgentPlanning => "agent.planning",
            Self::AgentRouting => "agent.routing",
            Self::AgentLatency => "agent.latency",
            Self::AgentPreset => "agent.preset",
            Self::AgentName => "agent.name",
            Self::AgentContextUsage => "agent.context_usage",
            Self::AgentStatus => "agent.status",
            Self::PolicyMode => "policy.mode",
            Self::Provider => "provider",
        }
    }

    /// Returns the built-in selector/toggle action, when this field has one.
    pub const fn builtin_action(self) -> Option<PaneAgentStatusField> {
        match self {
            Self::AgentModel => Some(PaneAgentStatusField::Model),
            Self::AgentReasoning => Some(PaneAgentStatusField::Reasoning),
            Self::AgentThinking => Some(PaneAgentStatusField::Thinking),
            Self::AgentPlanning => Some(PaneAgentStatusField::Planning),
            Self::AgentRouting => Some(PaneAgentStatusField::Routing),
            Self::AgentLatency => Some(PaneAgentStatusField::Latency),
            Self::AgentPreset => Some(PaneAgentStatusField::Preset),
            Self::PolicyMode => Some(PaneAgentStatusField::ApprovalPolicy),
            _ => None,
        }
    }

    /// Returns whether this field may use percentage formatting.
    pub const fn supports_percent(self) -> bool {
        matches!(self, Self::PaneProgress | Self::AgentContextUsage)
    }

    /// Returns whether the field is scoped to an agent pane.
    pub const fn is_agent_scoped(self) -> bool {
        matches!(
            self,
            Self::AgentModel
                | Self::AgentReasoning
                | Self::AgentThinking
                | Self::AgentPlanning
                | Self::AgentRouting
                | Self::AgentLatency
                | Self::AgentPreset
                | Self::AgentName
                | Self::AgentContextUsage
                | Self::AgentStatus
                | Self::PolicyMode
        )
    }
}

/// Supported built-in display formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneStatusFormat {
    /// Preserve the resolved display value.
    Full,
    /// Use the registry's compact built-in label.
    Short,
    /// Normalize a numeric value as a percentage.
    Percent,
}

impl PaneStatusFormat {
    /// Parses one public format name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "short" => Some(Self::Short),
            "percent" => Some(Self::Percent),
            _ => None,
        }
    }
}

/// Finite conditions supported by pane-status definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneStatusCondition {
    /// Show only in the agent view.
    AgentView,
    /// Show only outside the agent view.
    ShellView,
    /// Show only on the focused pane.
    Focused,
    /// Show only on an unfocused pane.
    Unfocused,
    /// Show only while pane-local agent work is active.
    Busy,
    /// Show only while pane-local agent work is inactive.
    Idle,
    /// Show only when the field capability is available.
    Supported,
    /// Show only when the resolved value is non-empty.
    Nonempty,
    /// Show only while viewing scrollback.
    Scrollback,
}

impl PaneStatusCondition {
    /// Parses one public condition name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "agent-view" => Some(Self::AgentView),
            "shell-view" => Some(Self::ShellView),
            "focused" => Some(Self::Focused),
            "unfocused" => Some(Self::Unfocused),
            "busy" => Some(Self::Busy),
            "idle" => Some(Self::Idle),
            "supported" => Some(Self::Supported),
            "nonempty" => Some(Self::Nonempty),
            "scrollback" => Some(Self::Scrollback),
            _ => None,
        }
    }
}

/// Theme role used for one pane-status segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PaneStatusStyle {
    /// Use the built-in field's state-aware style.
    #[default]
    Automatic,
    /// Scroll-position colors.
    ScrollIndicator,
    /// Terminal-progress colors.
    PaneProgress,
    /// Working-directory colors.
    PaneWorkingDirectory,
    /// Agent-model colors.
    AgentModel,
    /// Agent-reasoning colors.
    AgentReasoning,
    /// Idle agent-status colors.
    AgentStatusIdle,
    /// Running agent-status colors.
    AgentStatusRunning,
    /// Blocked agent-status colors.
    AgentStatusBlocked,
    /// Failed agent-status colors.
    AgentStatusFailed,
}

impl PaneStatusStyle {
    /// Parses one public style role.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "automatic" | "default" => Some(Self::Automatic),
            "scroll-indicator" => Some(Self::ScrollIndicator),
            "pane-progress" => Some(Self::PaneProgress),
            "pane-pwd" => Some(Self::PaneWorkingDirectory),
            "agent-model" => Some(Self::AgentModel),
            "agent-reasoning" => Some(Self::AgentReasoning),
            "agent-status-idle" => Some(Self::AgentStatusIdle),
            "agent-status-running" => Some(Self::AgentStatusRunning),
            "agent-status-blocked" => Some(Self::AgentStatusBlocked),
            "agent-status-failed" => Some(Self::AgentStatusFailed),
            _ => None,
        }
    }
}

/// Typed action attached to a rendered pane-status occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PaneStatusAction {
    /// The segment is read-only.
    None,
    /// Invoke the field's existing built-in selector or toggle.
    Builtin(PaneAgentStatusField),
    /// Open the pane-settings selector for the owning pane.
    OpenSettings,
    /// Execute trusted compiled terminal commands against the owning pane.
    Terminal {
        /// Commands admitted by the narrow configured-action allowlist.
        actions: Vec<PaneStatusTerminalAction>,
        /// Exact effective layer that supplied `on_click`.
        origin: Option<PaneStatusProviderOrigin>,
    },
    /// Execute one trusted, allowlisted agent control against the owning pane.
    Agent {
        /// Canonical slash command text.
        command: String,
        /// Exact effective layer that supplied `on_click`.
        origin: Option<PaneStatusProviderOrigin>,
    },
}

/// One terminal command whose implementation consumes an explicit pane target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneStatusTerminalCommand {
    /// Rename the owning pane.
    RenamePane,
    /// Enter or update copy mode for the owning pane.
    CopyMode,
    /// Copy the owning pane's active selection.
    CopySelection,
}

impl PaneStatusTerminalCommand {
    /// Parses only commands whose runtime handlers consume `-t` as a pane target.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "rename-pane" => Some(Self::RenamePane),
            "copy-mode" => Some(Self::CopyMode),
            "copy-selection" => Some(Self::CopySelection),
            _ => None,
        }
    }

    /// Returns the canonical runtime command name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RenamePane => "rename-pane",
            Self::CopyMode => "copy-mode",
            Self::CopySelection => "copy-selection",
        }
    }
}

/// Compiled arguments for one allowlisted pane-targeted terminal command.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneStatusTerminalAction {
    /// Typed command identity; arbitrary command names cannot enter dispatch.
    pub command: PaneStatusTerminalCommand,
    /// Validated arguments excluding the renderer-owned `-t <pane>` pair.
    pub arguments: Vec<String>,
}

/// Empty-output behavior for a pane-scoped command provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PaneStatusProviderEmptyBehavior {
    /// Hide the pill when the command emits no usable output.
    #[default]
    Hide,
    /// Render the configured label without a value.
    ShowEmpty,
    /// Retain the previous non-empty value for the same context.
    KeepPrevious,
}

/// Failure behavior for a pane-scoped command provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PaneStatusProviderErrorBehavior {
    /// Hide the pill after a failed command.
    #[default]
    Hide,
    /// Render a compact error value.
    ShowError,
    /// Retain the previous value for the same context.
    KeepPrevious,
}

/// Validated configuration for one pane-scoped command provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneStatusProviderDefinition {
    /// Shell-shaped source evaluated by permission policy before sandboxing.
    pub command: String,
    /// Exact effective configuration layer that supplied the command.
    pub origin: Option<PaneStatusProviderOrigin>,
    /// Minimum refresh interval in milliseconds.
    pub interval_ms: u64,
    /// Optional value shown before the first successful refresh.
    pub initial: Option<String>,
    /// Maximum execution time in milliseconds.
    pub timeout_ms: u64,
    /// Empty-output behavior.
    pub empty_behavior: PaneStatusProviderEmptyBehavior,
    /// Execution-failure behavior.
    pub error_behavior: PaneStatusProviderErrorBehavior,
    /// Maximum Unicode scalar values retained from the first output line.
    pub max_output_chars: usize,
}

/// Trusted configuration provenance retained for provider admission.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneStatusProviderOrigin {
    /// Stable configured layer name recorded by effective-config composition.
    pub layer_name: String,
    /// Configuration scope of the exact source layer.
    pub scope: PaneStatusProviderScope,
    /// Optional source document path.
    pub path: Option<String>,
    /// Whether the exact source layer is trusted for executable configuration.
    pub trusted: bool,
}

/// Configuration scope retained without coupling terminal presentation to config parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneStatusProviderScope {
    /// Primary user configuration.
    Primary,
    /// Project overlay configuration.
    ProjectOverlay,
    /// Session-local live override.
    LiveOverride,
}

/// Rail containing a pane-status occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneStatusRail {
    /// Title-adjacent status rail.
    Left,
    /// Right-aligned status rail.
    Right,
}

/// Stable identity of one template occurrence within a configured rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneStatusOccurrenceId {
    /// Rail containing the occurrence.
    pub rail: PaneStatusRail,
    /// Zero-based marker ordinal within that rail.
    pub ordinal: u16,
}

/// Semantic identity carried from resolution through styling and hit testing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneStatusSegmentIdentity {
    /// Stable pane that owns this occurrence.
    pub owner_pane_id: PaneId,
    /// Stable occurrence within the configured rail.
    pub occurrence: PaneStatusOccurrenceId,
    /// Built-in source field.
    pub field: PaneStatusField,
    /// Resolved theme role.
    pub style: PaneStatusStyle,
    /// Optional palette-name color channel overrides.
    pub color_overrides: FramePillColorOverrides,
    /// Resolved typed interaction.
    pub action: PaneStatusAction,
    /// Compact display alternative retained for later whole-pill layout.
    pub compact_display: String,
    /// Minimum useful value width retained for later whole-pill layout.
    pub min_width: Option<usize>,
    /// Maximum configured value width.
    pub max_width: Option<usize>,
    /// Configured retention priority.
    pub priority: u8,
    /// Deterministic generation of the effective status configuration.
    pub config_generation: u64,
    /// Deterministic generation of relevant pane context.
    pub context_generation: u64,
}

/// Effective definition of one named or bare built-in pane pill.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneStatusPillDefinition {
    /// Built-in source field.
    pub field: PaneStatusField,
    /// Command provider source when `field` is [`PaneStatusField::Provider`].
    pub provider: Option<PaneStatusProviderDefinition>,
    /// Optional text prepended to the formatted value.
    pub label: Option<String>,
    /// Primary display format.
    pub format: PaneStatusFormat,
    /// Compact display format retained for the later overflow planner.
    pub compact_format: PaneStatusFormat,
    /// Finite AND-combined visibility conditions.
    pub when: Vec<PaneStatusCondition>,
    /// Minimum useful value width retained for later layout policy.
    pub min_width: Option<usize>,
    /// Maximum displayed value width.
    pub max_width: Option<usize>,
    /// Retention priority retained for later layout policy.
    pub priority: u8,
    /// Theme role.
    pub style: PaneStatusStyle,
    /// Optional palette-name color channel overrides.
    pub color_overrides: FramePillColorOverrides,
    /// Typed built-in or read-only action.
    pub action: PaneStatusAction,
}

impl PaneStatusPillDefinition {
    /// Builds the registry defaults for one bare built-in field.
    pub fn builtin(field: PaneStatusField) -> Self {
        let format = if matches!(
            field,
            PaneStatusField::AgentThinking
                | PaneStatusField::AgentPlanning
                | PaneStatusField::AgentRouting
        ) {
            PaneStatusFormat::Short
        } else {
            PaneStatusFormat::Full
        };
        let when = if field.is_agent_scoped() {
            vec![
                PaneStatusCondition::AgentView,
                PaneStatusCondition::Supported,
                PaneStatusCondition::Nonempty,
            ]
        } else if matches!(
            field,
            PaneStatusField::HistoryPosition | PaneStatusField::PaneWorkingDirectory
        ) {
            vec![
                PaneStatusCondition::Scrollback,
                PaneStatusCondition::Nonempty,
            ]
        } else {
            vec![PaneStatusCondition::Nonempty]
        };
        Self {
            field,
            provider: None,
            label: None,
            format,
            compact_format: PaneStatusFormat::Short,
            when,
            min_width: None,
            max_width: None,
            priority: 50,
            style: PaneStatusStyle::Automatic,
            color_overrides: FramePillColorOverrides::default(),
            action: field
                .builtin_action()
                .map(PaneStatusAction::Builtin)
                .unwrap_or(PaneStatusAction::None),
        }
    }
}

/// Complete effective pane-status configuration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneStatusConfig {
    /// Selected preset expanded before explicit configuration overrides.
    pub preset: PaneStatusPreset,
    /// Title-adjacent template.
    pub left_status: String,
    /// Right-aligned template.
    pub right_status: String,
    /// Whole-pill fitting behavior when configured status items do not fit.
    pub overflow: PaneStatusOverflowPolicy,
    /// Minimum display-cell budget retained for the pane title when possible.
    pub title_min_width: usize,
    /// Named built-in definitions referenced as `pill.<name>`.
    pub pills: BTreeMap<String, PaneStatusPillDefinition>,
}

impl PaneStatusConfig {
    /// Expands one public preset name into typed defaults.
    pub fn from_preset_name(name: &str) -> Option<Self> {
        PaneStatusPreset::parse(name).map(PaneStatusPreset::defaults)
    }

    /// Returns the selected preset's canonical public name.
    pub const fn preset_name(&self) -> &'static str {
        self.preset.as_str()
    }

    /// Returns a deterministic generation for stable segment identities.
    pub fn generation(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }

    /// Reports whether named command-provider execution definitions are unchanged.
    pub fn providers_eq(&self, other: &Self) -> bool {
        self.pills
            .iter()
            .filter_map(|(name, definition)| {
                definition
                    .provider
                    .as_ref()
                    .map(|provider| (name, provider))
            })
            .eq(other.pills.iter().filter_map(|(name, definition)| {
                definition
                    .provider
                    .as_ref()
                    .map(|provider| (name, provider))
            }))
    }
}

impl Default for PaneStatusConfig {
    fn default() -> Self {
        PaneStatusPreset::Standard.defaults()
    }
}
