//! Skill discovery and loading.
//!
//! Skills are reusable markdown workflow descriptions stored as built-ins,
//! below the user configuration root, or below a trusted project's `.mezzanine`
//! and additive `.agents` skill roots, in native-first order. This module keeps
//! discovery deterministic and side-effect free:
//! it reads `SKILL.md` metadata for catalogs, loads full skill text only on
//! explicit invocation, and never executes auxiliary skill files.

use crate::config::{
    CURRENT_CONFIG_SCHEMA_VERSION, config_change_setting_path_annotations_markdown,
    config_change_setting_path_description,
};
use crate::ui::command::baseline_commands;
use crate::{MezError, MezErrorKind, Result};
use include_dir::{Dir, include_dir};
use mez_agent::{
    CONFIG_CHANGE_OPERATION_NAMES, CONFIG_CHANGE_VALUE_DESCRIPTION, baseline_slash_commands,
    is_valid_skill_name, parse_skill_document, split_skill_front_matter,
};
use mez_mux::theme::UI_COLOR_SLOT_NAMES;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

mod safe_read;

use mez_agent::{
    SKILL_FILE_NAME, SkillCatalog, SkillDiagnostic, SkillDocument, SkillSource, SkillSummary,
};

/// Directory name that contains user or project skills.
pub const SKILLS_DIRECTORY_NAME: &str = "skills";
/// Stable name for the built-in skill-authoring workflow.
pub const BUILTIN_CREATE_SKILL_NAME: &str = "create-skill";
/// Stable name for the built-in macro-authoring workflow.
pub const BUILTIN_CREATE_MACRO_NAME: &str = "create-macro";
/// Stable name for the built-in documentation memory workflow.
pub const BUILTIN_ADD_DOC_SKILL_NAME: &str = "add-doc";
/// Stable name for the built-in issue filing workflow.
pub const BUILTIN_ADD_ISSUES_SKILL_NAME: &str = "add-issues";
/// Stable name for the built-in research memory workflow.
pub const BUILTIN_ADD_RESEARCH_SKILL_NAME: &str = "add-research";
/// Stable name for the built-in issue fixing workflow.
pub const BUILTIN_FIX_ISSUES_SKILL_NAME: &str = "fix-issues";
/// Stable name for coordinated issue fixing in isolated worker worktrees.
pub const BUILTIN_FIX_ISSUES_PARALLEL_SKILL_NAME: &str = "fix-issues-parallel";
/// Stable name for the built-in Mezzanine reference workflow.
pub const BUILTIN_MEZ_REFERENCE_SKILL_NAME: &str = "mez-reference";
/// Virtual path prefix used for built-in skills that do not live on disk.
pub const BUILTIN_SKILL_PATH_PREFIX: &str = "<builtin>";

/// Embedded built-in skill directory shipped with the crate.
static BUILTIN_SKILLS: Dir<'_> =
    include_dir!("$CARGO_MANIFEST_DIR/src/integrations/skills/builtin");

const BUILTIN_CREATE_SKILL_DESCRIPTION: &str = "Create or modify concise Mezzanine skills in user or project scope. Use when the user asks to add, update, refactor, or repair a skill, SKILL.md, or skill resources.";
const BUILTIN_CREATE_MACRO_DESCRIPTION: &str = "Create or modify Mezzanine agent macros in user or project scope. Use when the user asks to add, update, refactor, or repair a macro, MACRO.md, or macro workflow.";
const BUILTIN_ADD_DOC_SKILL_DESCRIPTION: &str =
    "Use when the user asks to save durable documentation or reference content into memory.";
const BUILTIN_ADD_ISSUES_SKILL_DESCRIPTION: &str =
    "Use when recent findings should be turned into Mezzanine project issue tracker entries.";
const BUILTIN_ADD_RESEARCH_SKILL_DESCRIPTION: &str =
    "Use when the user asks to save durable research findings into memory.";
const BUILTIN_FIX_ISSUES_SKILL_DESCRIPTION: &str = "Work the current project's mez issues to verified resolution in the main agent, using one persistent subagent only for independent review.";
const BUILTIN_FIX_ISSUES_PARALLEL_SKILL_DESCRIPTION: &str = "Resolve the current project's mez issues in parallel using a main coordinator, medium implementation agents in isolated worktrees, and a large review agent per implementer, with verified integration into the main branch before reassignment.";
const BUILTIN_MEZ_REFERENCE_SKILL_DESCRIPTION: &str = "Use Mezzanine terminal commands, agent slash commands, skill invocation, common workflows, and live config_change schema guidance without rediscovering the command or config surface.";

#[derive(Debug, Deserialize)]
struct SkillFrontMatter {
    /// Stable skill identifier declared by the skill author.
    name: String,
    /// Short model-facing description of when the skill should be used.
    description: String,
    /// Schema version for a Mez-managed materialized built-in skill copy.
    #[serde(default)]
    mez_managed_version: Option<u64>,
}

/// Outcome for one user-scope built-in skill synchronization decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedBuiltinSkillSyncStatus {
    /// A missing user-scope built-in copy was created.
    Created,
    /// A managed but stale or incomplete user-scope built-in copy was replaced.
    ReplacedStale,
    /// A malformed user-scope built-in override was replaced.
    ReplacedMalformed,
    /// A valid user override without the Mez-managed marker was preserved.
    PreservedOverride,
    /// The managed user-scope copy already matched the built-in payload.
    Current,
}

impl ManagedBuiltinSkillSyncStatus {
    /// Returns the stable report label for this status.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::ReplacedStale => "replaced-stale",
            Self::ReplacedMalformed => "replaced-malformed",
            Self::PreservedOverride => "preserved-override",
            Self::Current => "current",
        }
    }
}

/// Synchronization result for one built-in skill directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBuiltinSkillSyncEntry {
    /// Built-in skill name that was checked.
    pub name: String,
    /// User-scope skill directory checked or written.
    pub path: PathBuf,
    /// Final decision for the skill directory.
    pub status: ManagedBuiltinSkillSyncStatus,
}

/// Report for a managed built-in skill synchronization pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedBuiltinSkillSyncReport {
    /// Per-built-in synchronization decisions in deterministic skill order.
    pub entries: Vec<ManagedBuiltinSkillSyncEntry>,
}

impl ManagedBuiltinSkillSyncReport {
    /// Counts entries with the requested status.
    pub fn count(&self, status: ManagedBuiltinSkillSyncStatus) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.status == status)
            .count()
    }
}

struct BuiltinSkillAsset {
    relative_path: PathBuf,
    contents: String,
}

/// Ordered project skill roots under the already authorized trust boundary.
/// Native placement wins at equal source rank; no ancestor discovery or writes
/// occur here. The same policy supplies model-selected path authorization.
pub(crate) fn project_skill_roots(project: &Path) -> [PathBuf; 2] {
    [
        project.join(".mezzanine/skills"),
        project.join(".agents/skills"),
    ]
}

/// Finds a selected project's exact document path among live authorized roots.
/// A summary path selects only within that policy, never grants its own root.
pub(crate) fn project_skill_root_for_summary(
    project: &Path,
    summary: &SkillSummary,
) -> Option<PathBuf> {
    project_skill_roots(project).into_iter().find(|root| {
        summary.source == SkillSource::Project
            && summary.path == root.join(&summary.name).join(SKILL_FILE_NAME)
    })
}

/// Identifies shared placement only for a valid project summary's exact suffix.
/// This selects the protected shared loader, not model filesystem authority.
fn shared_skill_root(summary: &SkillSummary) -> Option<&Path> {
    let root = summary.path.parent()?.parent()?;
    (summary.source == SkillSource::Project
        && summary.path == root.join(&summary.name).join(SKILL_FILE_NAME)
        && root
            .file_name()
            .is_some_and(|name| name == SKILLS_DIRECTORY_NAME)
        && root
            .parent()?
            .file_name()
            .is_some_and(|name| name == ".agents"))
    .then_some(root)
}

/// Discovers the effective skill catalog for one user/project context.
///
/// # Parameters
/// - `user_config_root`: Primary Mezzanine configuration root, when known.
/// - `project_root`: Trusted project root for the active pane, when known.
pub fn discover_skill_catalog(
    user_config_root: Option<&Path>,
    project_root: Option<&Path>,
) -> SkillCatalog {
    let mut catalog = SkillCatalog::default();
    for summary in builtin_skill_summaries() {
        catalog.insert(summary);
    }
    if let Some(root) = user_config_root {
        discover_skills_under_root(
            &root.join(SKILLS_DIRECTORY_NAME),
            SkillSource::User,
            &mut catalog,
        );
    }
    if let Some(root) = project_root {
        let [native, shared] = project_skill_roots(root);
        discover_skills_under_root(&native, SkillSource::Project, &mut catalog);
        discover_shared_skills_under_root(&shared, &mut catalog);
    }
    catalog
}

/// Synchronizes Mez-managed built-in skill copies below the user skill root.
///
/// Missing built-ins are materialized, stale managed copies are replaced, and
/// valid user overrides without a management marker are preserved. The sync is
/// limited to the user configuration root and never inspects or mutates project
/// skill roots.
///
/// # Parameters
/// - `user_config_root`: Primary Mezzanine user configuration root.
pub fn sync_managed_builtin_skills(
    user_config_root: &Path,
) -> Result<ManagedBuiltinSkillSyncReport> {
    let mut report = ManagedBuiltinSkillSyncReport::default();
    for summary in builtin_skill_summaries() {
        let skill_dir = user_config_root
            .join(SKILLS_DIRECTORY_NAME)
            .join(&summary.name);
        let status = sync_one_managed_builtin_skill(&summary.name, &skill_dir)?;
        report.entries.push(ManagedBuiltinSkillSyncEntry {
            name: summary.name,
            path: skill_dir,
            status,
        });
    }
    Ok(report)
}

/// Synchronizes one built-in skill directory and returns its decision status.
fn sync_one_managed_builtin_skill(
    name: &str,
    skill_dir: &Path,
) -> Result<ManagedBuiltinSkillSyncStatus> {
    let skill_path = skill_dir.join(SKILL_FILE_NAME);
    let status = match fs::read_to_string(&skill_path) {
        Ok(text) => match classify_existing_builtin_skill_copy(name, &text) {
            ExistingBuiltinSkillCopy::Current => return Ok(ManagedBuiltinSkillSyncStatus::Current),
            ExistingBuiltinSkillCopy::ManagedStale => ManagedBuiltinSkillSyncStatus::ReplacedStale,
            ExistingBuiltinSkillCopy::UserOverride => {
                return Ok(ManagedBuiltinSkillSyncStatus::PreservedOverride);
            }
            ExistingBuiltinSkillCopy::Malformed => ManagedBuiltinSkillSyncStatus::ReplacedMalformed,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ManagedBuiltinSkillSyncStatus::Created
        }
        Err(error) => {
            return Err(MezError::new(
                MezErrorKind::Io,
                format!(
                    "failed to read managed built-in skill {} from {}: {}",
                    name,
                    skill_path.display(),
                    error
                ),
            ));
        }
    };
    write_builtin_skill_assets(name, skill_dir)?;
    Ok(status)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingBuiltinSkillCopy {
    Current,
    ManagedStale,
    UserOverride,
    Malformed,
}

/// Classifies an existing user-scope built-in skill directory before syncing.
fn classify_existing_builtin_skill_copy(name: &str, text: &str) -> ExistingBuiltinSkillCopy {
    let Ok((front_matter, _body)) = split_skill_front_matter(text) else {
        return ExistingBuiltinSkillCopy::Malformed;
    };
    let Ok(front_matter) = serde_norway::from_str::<SkillFrontMatter>(front_matter) else {
        return ExistingBuiltinSkillCopy::Malformed;
    };
    if front_matter.name != name || !is_valid_skill_name(&front_matter.name) {
        return ExistingBuiltinSkillCopy::Malformed;
    }
    if front_matter.description.trim().is_empty() {
        return ExistingBuiltinSkillCopy::Malformed;
    }
    let Some(version) = front_matter.mez_managed_version else {
        return ExistingBuiltinSkillCopy::UserOverride;
    };
    if version == CURRENT_CONFIG_SCHEMA_VERSION && text == managed_builtin_skill_text(name) {
        ExistingBuiltinSkillCopy::Current
    } else {
        ExistingBuiltinSkillCopy::ManagedStale
    }
}

/// Writes every materialized asset for one built-in skill directory.
///
/// Assets are staged in a hidden sibling directory and then swapped into place,
/// so a reader that walks these paths - a deferred `/list-skills` discovery, or a
/// second sync worker - never observes a truncated or half-written `SKILL.md`,
/// and two concurrent syncs cannot interleave writes inside one directory. The
/// previous copy is moved aside instead of deleted in place, so a failed install
/// can always restore it.
///
/// The staging root sits beside the skill root rather than inside it: discovery
/// lists the skill root one level deep, so a staged copy left there for even a
/// moment would surface as a directory whose name does not match its declared
/// skill name.
fn write_builtin_skill_assets(name: &str, skill_dir: &Path) -> Result<()> {
    /// Keeps staging and eviction paths of concurrent syncs apart.
    static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = skill_dir.parent().ok_or_else(|| {
        MezError::new(
            MezErrorKind::Io,
            format!(
                "managed built-in skill directory {} has no parent directory",
                skill_dir.display()
            ),
        )
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        MezError::new(
            MezErrorKind::Io,
            format!(
                "failed to create managed built-in skill directory {}: {}",
                parent.display(),
                error
            ),
        )
    })?;
    let stem = skill_dir
        .file_name()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string());
    let unique = format!(
        "{}-{}",
        std::process::id(),
        STAGING_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let staging_root = parent
        .parent()
        .map(|root| root.join(".mez-managed-skill-staging"))
        .unwrap_or_else(|| parent.to_path_buf());
    fs::create_dir_all(&staging_root).map_err(|error| {
        MezError::new(
            MezErrorKind::Io,
            format!(
                "failed to create the managed built-in skill staging directory {}: {}",
                staging_root.display(),
                error
            ),
        )
    })?;
    let staged = staging_root.join(format!("{stem}.{unique}.staging"));
    let evicted = staging_root.join(format!("{stem}.{unique}.evicted"));
    let _ = fs::remove_dir_all(&staged);
    let _ = fs::remove_dir_all(&evicted);
    for asset in builtin_skill_assets(name)? {
        let path = staged.join(&asset.relative_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                let _ = fs::remove_dir_all(&staged);
                MezError::new(
                    MezErrorKind::Io,
                    format!(
                        "failed to create managed built-in skill directory {}: {}",
                        parent.display(),
                        error
                    ),
                )
            })?;
        }
        fs::write(&path, asset.contents).map_err(|error| {
            let _ = fs::remove_dir_all(&staged);
            MezError::new(
                MezErrorKind::Io,
                format!(
                    "failed to write managed built-in skill asset {}: {}",
                    path.display(),
                    error
                ),
            )
        })?;
    }
    if skill_dir.exists() {
        fs::rename(skill_dir, &evicted).map_err(|error| {
            let _ = fs::remove_dir_all(&staged);
            MezError::new(
                MezErrorKind::Io,
                format!(
                    "failed to move the managed built-in skill directory {} aside: {}",
                    skill_dir.display(),
                    error
                ),
            )
        })?;
    }
    if let Err(error) = fs::rename(&staged, skill_dir) {
        if evicted.exists() {
            let _ = fs::rename(&evicted, skill_dir);
        }
        let _ = fs::remove_dir_all(&staged);
        return Err(MezError::new(
            MezErrorKind::Io,
            format!(
                "failed to install managed built-in skill directory {}: {}",
                skill_dir.display(),
                error
            ),
        ));
    }
    if evicted.exists() {
        // Best effort: the swap already succeeded, so an artifact left here is
        // only disk usage in a directory discovery never reads.
        let _ = fs::remove_dir_all(&evicted);
    }
    Ok(())
}

/// Returns every filesystem asset that belongs to one built-in skill.
fn builtin_skill_assets(name: &str) -> Result<Vec<BuiltinSkillAsset>> {
    if builtin_skill_summaries()
        .iter()
        .any(|summary| summary.name == name)
    {
        Ok(vec![BuiltinSkillAsset {
            relative_path: PathBuf::from(SKILL_FILE_NAME),
            contents: managed_builtin_skill_text(name),
        }])
    } else {
        Err(MezError::invalid_args(format!(
            "unknown built-in skill {name:?}"
        )))
    }
}

/// Returns one built-in skill's materialized `SKILL.md` text with marker data.
fn managed_builtin_skill_text(name: &str) -> String {
    let text = builtin_skill_text(name).unwrap_or_default();
    let Some(after_open) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    else {
        return text;
    };
    format!(
        "---\nmez_managed_version: {}\n{}",
        CURRENT_CONFIG_SCHEMA_VERSION, after_open
    )
}

/// Loads the full markdown for one skill summary.
///
/// # Parameters
/// - `summary`: Skill metadata returned by `discover_skill_catalog`.
pub fn load_skill_document(summary: &SkillSummary) -> Result<SkillDocument> {
    if summary.source == SkillSource::Builtin {
        let Some(text) = builtin_skill_text(&summary.name) else {
            return Err(MezError::invalid_args(format!(
                "unknown built-in skill {:?}",
                summary.name
            )));
        };
        return Ok(SkillDocument {
            summary: summary.clone(),
            text,
        });
    }
    let text = if let Some(root) = shared_skill_root(summary) {
        safe_read::read_shared(root, &summary.name)?
    } else {
        fs::read_to_string(&summary.path).map_err(|error| {
            MezError::new(
                MezErrorKind::Io,
                format!(
                    "failed to read skill {} from {}: {}",
                    summary.name,
                    summary.path.display(),
                    error
                ),
            )
        })?
    };
    Ok(SkillDocument {
        summary: summary.clone(),
        text,
    })
}

/// Loads a model-selected winner from an explicitly authorized catalog root.
/// Reparsed metadata must match the selected summary; errors disclose no paths.
pub(crate) fn load_model_skill_document(
    summary: &SkillSummary,
    root: Option<&Path>,
) -> Result<SkillDocument> {
    let unavailable = || {
        MezError::forbidden(
            "selected skill unavailable or changed; request fresh metadata in a new turn",
        )
    };
    let text = if summary.source == SkillSource::Builtin {
        builtin_skill_text(&summary.name).ok_or_else(unavailable)?
    } else {
        let root = root.ok_or_else(unavailable)?;
        if summary.path != root.join(&summary.name).join(SKILL_FILE_NAME) {
            return Err(unavailable());
        }
        if shared_skill_root(summary).is_some() {
            safe_read::read_shared(root, &summary.name).map_err(|_| unavailable())?
        } else {
            safe_read::read(root, &summary.name).map_err(|_| unavailable())?
        }
    };
    let parsed = parse_skill_document(&text).map_err(|_| unavailable())?;
    if parsed.name != summary.name
        || parsed.description != summary.description
        || parsed.discovery != summary.discovery
    {
        return Err(unavailable());
    }
    Ok(SkillDocument {
        summary: summary.clone(),
        text,
    })
}

/// Returns the built-in skills shipped with Mezzanine.
fn builtin_skill_summaries() -> Vec<SkillSummary> {
    [
        (BUILTIN_CREATE_SKILL_NAME, BUILTIN_CREATE_SKILL_DESCRIPTION),
        (BUILTIN_CREATE_MACRO_NAME, BUILTIN_CREATE_MACRO_DESCRIPTION),
        (
            BUILTIN_ADD_DOC_SKILL_NAME,
            BUILTIN_ADD_DOC_SKILL_DESCRIPTION,
        ),
        (
            BUILTIN_ADD_ISSUES_SKILL_NAME,
            BUILTIN_ADD_ISSUES_SKILL_DESCRIPTION,
        ),
        (
            BUILTIN_ADD_RESEARCH_SKILL_NAME,
            BUILTIN_ADD_RESEARCH_SKILL_DESCRIPTION,
        ),
        (
            BUILTIN_FIX_ISSUES_SKILL_NAME,
            BUILTIN_FIX_ISSUES_SKILL_DESCRIPTION,
        ),
        (
            BUILTIN_FIX_ISSUES_PARALLEL_SKILL_NAME,
            BUILTIN_FIX_ISSUES_PARALLEL_SKILL_DESCRIPTION,
        ),
        (
            BUILTIN_MEZ_REFERENCE_SKILL_NAME,
            BUILTIN_MEZ_REFERENCE_SKILL_DESCRIPTION,
        ),
    ]
    .into_iter()
    .map(|(name, description)| SkillSummary {
        name: name.to_string(),
        description: description.to_string(),
        discovery: None,
        source: SkillSource::Builtin,
        path: builtin_skill_path(name),
    })
    .collect()
}

/// Returns the virtual path used for a built-in skill.
///
/// # Parameters
/// - `name`: Built-in skill name.
fn builtin_skill_path(name: &str) -> PathBuf {
    PathBuf::from(BUILTIN_SKILL_PATH_PREFIX)
        .join(name)
        .join(SKILL_FILE_NAME)
}

/// Returns the static markdown for one built-in skill.
///
/// # Parameters
/// - `name`: Built-in skill name.
fn builtin_skill_text(name: &str) -> Option<String> {
    match name {
        BUILTIN_CREATE_SKILL_NAME
        | BUILTIN_CREATE_MACRO_NAME
        | BUILTIN_ADD_DOC_SKILL_NAME
        | BUILTIN_ADD_ISSUES_SKILL_NAME
        | BUILTIN_ADD_RESEARCH_SKILL_NAME
        | BUILTIN_FIX_ISSUES_SKILL_NAME
        | BUILTIN_FIX_ISSUES_PARALLEL_SKILL_NAME => {
            embedded_builtin_skill_text(name).map(ToString::to_string)
        }
        BUILTIN_MEZ_REFERENCE_SKILL_NAME => {
            embedded_builtin_skill_text(name).map(format_builtin_mez_reference_skill)
        }
        _ => None,
    }
}

/// Returns one embedded built-in skill's `SKILL.md` contents.
fn embedded_builtin_skill_text(name: &str) -> Option<&'static str> {
    let path = Path::new(name).join(SKILL_FILE_NAME);
    BUILTIN_SKILLS
        .get_file(path)
        .and_then(|file| file.contents_utf8())
}

/// Formats the built-in reference skill with the live command and config schema.
fn format_builtin_mez_reference_skill(template: &str) -> String {
    let theme_slots = UI_COLOR_SLOT_NAMES
        .iter()
        .map(|slot| format!("- `theme.colors.{slot}`"))
        .collect::<Vec<_>>()
        .join("\n");
    let terminal_commands = baseline_commands()
        .into_iter()
        .map(|command| format!("- `:{}`", command.name))
        .collect::<Vec<_>>()
        .join("\n");
    let agent_commands = baseline_slash_commands()
        .into_iter()
        .map(|command| {
            if command.aliases.is_empty() {
                format!("- `/{}`", command.name)
            } else {
                let aliases = command
                    .aliases
                    .iter()
                    .map(|alias| format!("`/{alias}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("- `/{}` (aliases: {})", command.name, aliases,)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{}\n\n## Terminal command index\n\n{}\n\n## Agent shell slash command index\n\n{}\n\n## Live config_change reference\n\nAllowed operations: `{}`.\n\nValue shape: {}\n\nSupported setting paths:\n{}\n\nTheme color slots:\n{}\n\nAnnotated setting paths:\n\n{}",
        template.trim_end(),
        terminal_commands,
        agent_commands,
        CONFIG_CHANGE_OPERATION_NAMES.join("`, `"),
        CONFIG_CHANGE_VALUE_DESCRIPTION,
        config_change_setting_path_description(),
        theme_slots,
        config_change_setting_path_annotations_markdown(),
    )
}

/// Enumerates only the protected shared root through a no-follow descriptor.
/// Missing placement is inert; unsafe roots are diagnosed without listing the
/// unrelated directory behind a namespace alias. Entry parsing stays shared.
fn discover_shared_skills_under_root(root: &Path, catalog: &mut SkillCatalog) {
    let names = match safe_read::shared_entry_names(root) {
        Ok(names) => names,
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return,
        Err(_) => {
            catalog.diagnostics.push(SkillDiagnostic {
                path: root.to_path_buf(),
                message: "shared skill root unavailable".into(),
            });
            return;
        }
    };
    for name in names {
        let directory = root.join(name);
        let skill_path = directory.join(SKILL_FILE_NAME);
        match read_skill_summary(&directory, &skill_path, SkillSource::Project) {
            Ok(summary) => catalog.insert(summary),
            Err(message) => catalog.diagnostics.push(SkillDiagnostic {
                path: skill_path,
                message,
            }),
        }
    }
}

/// Discovers valid direct child directories under the legacy user/native root.
/// Reads remain side-effect free; invalid entries add non-fatal diagnostics and
/// leave existing winner precedence intact.
fn discover_skills_under_root(root: &Path, source: SkillSource, catalog: &mut SkillCatalog) {
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            catalog.diagnostics.push(SkillDiagnostic {
                path: root.to_path_buf(),
                message: format!("skill root is unreadable: {error}"),
            });
            return;
        }
    };
    if !metadata.is_dir() {
        catalog.diagnostics.push(SkillDiagnostic {
            path: root.to_path_buf(),
            message: "skill root is not a directory".to_string(),
        });
        return;
    }
    let mut entries = match fs::read_dir(root) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect::<Vec<_>>(),
        Err(error) => {
            catalog.diagnostics.push(SkillDiagnostic {
                path: root.to_path_buf(),
                message: format!("skill root could not be listed: {error}"),
            });
            return;
        }
    };
    entries.sort();
    for path in entries {
        let skill_path = path.join(SKILL_FILE_NAME);
        match read_skill_summary(&path, &skill_path, source) {
            Ok(summary) => catalog.insert(summary),
            Err(message) => catalog.diagnostics.push(SkillDiagnostic {
                path: skill_path,
                message,
            }),
        }
    }
}

/// Reads and validates one candidate skill directory.
///
/// # Parameters
/// - `directory`: Skill directory whose basename must match the declared name.
/// - `skill_path`: Path to the candidate `SKILL.md` file.
/// - `source`: Source scope assigned to the resulting skill.
fn read_skill_summary(
    directory: &Path,
    skill_path: &Path,
    source: SkillSource,
) -> std::result::Result<SkillSummary, String> {
    if !directory.is_dir() {
        return Err("skill entry is not a directory".to_string());
    }
    let directory_name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "skill directory name is not valid UTF-8".to_string())?;
    if !is_valid_skill_name(directory_name) {
        return Err(format!(
            "skill directory name {directory_name:?} is invalid"
        ));
    }
    let root = directory
        .parent()
        .ok_or_else(|| "skill root unavailable".to_string())?;
    let shared = source == SkillSource::Project
        && root
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == ".agents");
    let text = if shared {
        safe_read::read_shared(root, directory_name)
    } else {
        safe_read::read(root, directory_name)
    }
    .map_err(|error| format!("failed to read SKILL.md: {error}"))?;
    let document = parse_skill_document(&text).map_err(|error| error.message().to_string())?;
    if document.name != directory_name {
        return Err(format!(
            "skill name {:?} does not match directory {:?}",
            document.name, directory_name
        ));
    }
    Ok(SkillSummary {
        name: document.name,
        description: document.description,
        discovery: document.discovery,
        source,
        path: skill_path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        BUILTIN_ADD_DOC_SKILL_NAME, BUILTIN_ADD_ISSUES_SKILL_NAME, BUILTIN_ADD_RESEARCH_SKILL_NAME,
        BUILTIN_CREATE_MACRO_NAME, BUILTIN_CREATE_SKILL_NAME, BUILTIN_FIX_ISSUES_SKILL_NAME,
        BUILTIN_MEZ_REFERENCE_SKILL_NAME, BUILTIN_SKILL_PATH_PREFIX, ManagedBuiltinSkillSyncStatus,
        discover_skill_catalog, load_skill_document, managed_builtin_skill_text,
        sync_managed_builtin_skills,
    };
    use mez_agent::{SkillSource, skill_context_text, split_skill_front_matter};
    use std::fs;
    use std::path::{Path, PathBuf};

    mod parallel;
    mod shared;

    /// Creates a unique temporary root for skill-discovery tests without
    /// adding test-only dependencies to the production crate graph.
    ///
    /// # Parameters
    /// - `label`: Human-readable suffix used to identify the fixture root.
    fn test_temp_root(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mez-skills-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// Writes one valid skill fixture into the requested root.
    ///
    /// # Parameters
    /// - `root`: The skills root receiving the fixture directory.
    /// - `name`: Skill name and directory basename.
    /// - `description`: Front matter description to store.
    /// - `body`: Markdown instruction body.
    fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .unwrap();
    }

    /// Checks the loadable fix-issues discovery contract independently of its
    /// virtual or synchronized filesystem source.
    ///
    /// The discovery examples must remain real JSON action objects with exactly
    /// the supported fields: rationale and project selection are not filters.
    fn assert_fix_issues_discovery_contract(text: &str) {
        let examples = text
            .lines()
            .filter(|line| line.starts_with("{\"type\":\"issue_query\""))
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(examples.len(), 2, "missing broad discovery examples");
        for (example, state) in examples.iter().zip(["in-progress", "open"]) {
            assert_eq!(example.as_object().unwrap().len(), 6);
            assert_eq!(example["type"], "issue_query");
            assert_eq!(example["state"], state);
            assert!(example.get("kind").unwrap().is_null());
            assert!(example.get("text").unwrap().is_null());
            assert_eq!(example["limit"], 200);
            assert_eq!(example["refresh"], false);
            assert!(example.get("scope").is_none());
            assert!(example.get("project").is_none());
            let payload = mez_agent::parse_maap_action_json(&example.to_string())
                .unwrap()
                .payload;
            assert!(matches!(
                payload,
                mez_agent::AgentActionPayload::IssueQuery { .. }
            ));
        }
        for contract in [
            "literal substring filter",
            "batch rationale",
            "tasks and defects",
            "omitted or null",
            "query.project",
            "pane working directory",
            "shell `cd`",
            "no `scope` or `project` parameter",
            "count: 0",
            "unchanged_issue_query",
            "reused_action_id",
            "execution/I/O failure",
            "refresh: true",
            "external-change evidence",
            "reaches the limit",
            "pagination",
            "explicit single-issue",
        ] {
            assert!(
                text.contains(contract),
                "missing discovery contract: {contract}"
            );
        }
    }

    /// Checks the working and review boundaries in both representations.
    fn assert_fix_issues_scope_contract(text: &str) {
        for contract in [
            "before expanding the plan",
            "exact candidate diff or base/head reference",
            "exclude unrelated dirty changes",
            "they do not affect the verdict",
            "Review must pass on the final candidate before resolution",
            "one focused comparison against the base",
            "only when material and supported by evidence already in hand",
            "Creating an incidental issue does not interrupt the active issue",
            "stop after resolving or deferring that issue",
        ] {
            assert!(
                text.contains(contract),
                "missing scope contract: {contract}"
            );
        }
    }

    /// Verifies managed synchronization delivers the discovery and scope contracts through
    /// normal catalog loading after replacing a stale managed fix-issues copy.
    /// A valid unmarked override must instead survive byte-for-byte; this uses
    /// temporary user roots and never touches installed user skill settings.
    #[test]
    fn managed_fix_issues_sync_loads_discovery_and_preserves_user_override() {
        let root = test_temp_root("fix-issues-discovery-sync");
        let user_root = root.join("user");
        sync_managed_builtin_skills(&user_root).unwrap();
        let path = user_root.join("skills/fix-issues/SKILL.md");
        fs::write(
            &path,
            "---\nmez_managed_version: 0\nname: fix-issues\ndescription: stale\n---\n\nold body\n",
        )
        .unwrap();
        let synced = sync_managed_builtin_skills(&user_root).unwrap();
        assert_eq!(
            synced
                .entries
                .iter()
                .find(|entry| entry.name == "fix-issues")
                .unwrap()
                .status,
            ManagedBuiltinSkillSyncStatus::ReplacedStale
        );
        let catalog = discover_skill_catalog(Some(&user_root), None);
        let document =
            load_skill_document(catalog.get(BUILTIN_FIX_ISSUES_SKILL_NAME).unwrap()).unwrap();
        assert_eq!(document.summary.source, SkillSource::User);
        assert_eq!(document.text, managed_builtin_skill_text("fix-issues"));
        assert_fix_issues_discovery_contract(&document.text);
        assert_fix_issues_scope_contract(&document.text);
        write_skill(
            &user_root.join("skills"),
            "fix-issues",
            "Custom workflow",
            "Keep this user's issue workflow.",
        );
        let original = fs::read(&path).unwrap();
        let synced = sync_managed_builtin_skills(&user_root).unwrap();
        assert_eq!(
            synced
                .entries
                .iter()
                .find(|entry| entry.name == "fix-issues")
                .unwrap()
                .status,
            ManagedBuiltinSkillSyncStatus::PreservedOverride
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        let catalog = discover_skill_catalog(Some(&user_root), None);
        assert!(
            load_skill_document(catalog.get(BUILTIN_FIX_ISSUES_SKILL_NAME).unwrap())
                .unwrap()
                .text
                .contains("Keep this user's issue workflow.")
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Checks both shipped and synchronized issue-filing guidance for explicit
    /// objectives and agent-completable acceptance criteria. The exception for
    /// unresolved scope or access must retain concrete blockers, direct user
    /// questions and a subsequent issue update rather than imply readiness.
    #[test]
    fn add_issues_requires_agent_completion_or_explicit_user_clarification() {
        let catalog = discover_skill_catalog(None, None);
        let builtin =
            load_skill_document(catalog.get(BUILTIN_ADD_ISSUES_SKILL_NAME).unwrap()).unwrap();
        let root = test_temp_root("add-issues-completion-contract");
        sync_managed_builtin_skills(&root).unwrap();
        let catalog = discover_skill_catalog(Some(&root), None);
        let managed =
            load_skill_document(catalog.get(BUILTIN_ADD_ISSUES_SKILL_NAME).unwrap()).unwrap();
        assert_eq!(managed.summary.source, SkillSource::User);
        for text in [&builtin.text, &managed.text] {
            for requirement in [
                "Every filed issue must have a clear objective",
                "observable acceptance criteria",
                "workable to completion by an agent",
                "may still file an issue",
                "Needs user clarification",
                "ask the user specific questions",
                "unresolved decisions, information, access or external dependencies",
                "update the filed issue",
                "Do not describe the issue as ready",
            ] {
                assert!(
                    text.contains(requirement),
                    "missing issue completion contract: {requirement}"
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// Verifies managed built-in synchronization materializes user-scope
    /// copies, preserves valid user overrides, replaces stale or malformed
    /// managed entries, and never touches trusted project skill directories.
    #[test]
    fn managed_builtin_skill_sync_updates_only_managed_user_scope_copies() {
        let root = test_temp_root("managed-sync");
        let user_root = root.join("user");
        let project_root = root.join("repo");

        let created = sync_managed_builtin_skills(&user_root).unwrap();

        assert_eq!(created.entries.len(), 8);
        assert_eq!(
            created.count(ManagedBuiltinSkillSyncStatus::Created),
            created.entries.len()
        );
        let create_skill_text =
            fs::read_to_string(user_root.join("skills/create-skill/SKILL.md")).unwrap();
        assert!(create_skill_text.contains("mez_managed_version:"));
        assert!(create_skill_text.contains("name: create-skill"));

        write_skill(
            &user_root.join("skills"),
            "create-skill",
            "Custom workflow",
            "Keep the user's override.",
        );
        fs::write(
            user_root.join("skills/add-doc/SKILL.md"),
            "---\nmez_managed_version: 0\nname: add-doc\ndescription: Stale managed copy\n---\n\nold body\n",
        )
        .unwrap();
        fs::create_dir_all(user_root.join("skills/add-doc/references")).unwrap();
        fs::write(
            user_root.join("skills/add-doc/references/stale.md"),
            "stale auxiliary file",
        )
        .unwrap();
        fs::write(
            user_root.join("skills/add-issues/SKILL.md"),
            "not valid skill front matter\n",
        )
        .unwrap();
        write_skill(
            &project_root.join(".mezzanine/skills"),
            "add-doc",
            "Project add doc workflow",
            "Project skill must remain untouched.",
        );

        let synced = sync_managed_builtin_skills(&user_root).unwrap();
        let status = |name: &str| {
            synced
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.status)
                .unwrap()
        };

        assert_eq!(
            status("create-skill"),
            ManagedBuiltinSkillSyncStatus::PreservedOverride
        );
        assert_eq!(
            status("add-doc"),
            ManagedBuiltinSkillSyncStatus::ReplacedStale
        );
        assert_eq!(
            status("add-issues"),
            ManagedBuiltinSkillSyncStatus::ReplacedMalformed
        );
        assert!(
            !user_root
                .join("skills/add-doc/references/stale.md")
                .exists()
        );
        let add_issues_text =
            fs::read_to_string(user_root.join("skills/add-issues/SKILL.md")).unwrap();
        assert!(add_issues_text.contains("mez_managed_version:"));
        assert!(add_issues_text.contains("name: add-issues"));
        assert!(add_issues_text.contains("future agent to complete the work"));
        assert!(add_issues_text.contains("current-turn evidence or source"));
        assert!(add_issues_text.contains("a full implementation plan"));
        assert!(add_issues_text.contains("relevant constraints and validation expectations"));
        assert!(add_issues_text.contains("Do not create an issue from a vague memory"));
        let project_text =
            fs::read_to_string(project_root.join(".mezzanine/skills/add-doc/SKILL.md")).unwrap();
        assert!(project_text.contains("Project skill must remain untouched."));
    }

    /// Verifies a replacement sync swaps skill directories into place.
    ///
    /// A worker runs this sync outside the serialized actor, so the staging copy
    /// must stay outside the scanned skill root and no staging or eviction
    /// artifact may survive: discovery lists the skill root one level deep, and a
    /// directory left there would be reported as a skill whose name does not
    /// match its declared front matter.
    #[test]
    fn managed_builtin_skill_sync_swaps_copies_without_staging_leftovers() {
        let root = test_temp_root("managed-sync-swap");
        let user_root = root.join("user");

        let created = sync_managed_builtin_skills(&user_root).unwrap();
        assert_eq!(created.entries.len(), 8);
        fs::write(
            user_root.join("skills/add-issues/SKILL.md"),
            "not valid skill front matter\n",
        )
        .unwrap();

        let synced = sync_managed_builtin_skills(&user_root).unwrap();
        assert_eq!(
            synced.count(ManagedBuiltinSkillSyncStatus::ReplacedMalformed),
            1
        );
        assert_eq!(
            fs::read_to_string(user_root.join("skills/add-issues/SKILL.md")).unwrap(),
            managed_builtin_skill_text("add-issues")
        );

        let catalog = discover_skill_catalog(Some(&user_root), None);
        assert_eq!(catalog.names().len(), 8);
        let staging_diagnostics = catalog
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                let path = diagnostic.path.to_string_lossy();
                path.contains(".staging") || path.contains(".evicted")
            })
            .collect::<Vec<_>>();
        assert!(
            staging_diagnostics.is_empty(),
            "a staged sync copy surfaced in discovery: {:?}",
            staging_diagnostics
        );
        let mut leftovers = Vec::new();
        for entry in fs::read_dir(user_root.join("skills")).unwrap() {
            let file_name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if file_name.contains(".staging") || file_name.contains(".evicted") {
                leftovers.push(file_name);
            }
        }
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
        assert_eq!(
            fs::read_dir(user_root.join(".mez-managed-skill-staging"))
                .unwrap()
                .count(),
            0,
            "the staging root is empty after a completed sync"
        );
    }

    /// Verifies user and project skill roots share the same layout while
    /// project skills override user skills with the same name.
    #[test]
    fn skill_catalog_discovers_roots_and_project_precedence() {
        let root = test_temp_root("precedence");
        let user_root = root.join("user");
        let project_root = root.join("repo");
        write_skill(
            &user_root.join("skills"),
            "ship-it",
            "User workflow",
            "user body",
        );
        write_skill(
            &project_root.join(".mezzanine/skills"),
            "ship-it",
            "Project workflow",
            "project body",
        );
        write_skill(
            &project_root.join(".mezzanine/skills"),
            "audit",
            "Audit workflow",
            "audit body",
        );

        let catalog = discover_skill_catalog(Some(&user_root), Some(&project_root));

        assert_eq!(
            catalog.names(),
            vec![
                "add-doc",
                "add-issues",
                "add-research",
                "audit",
                "create-macro",
                "create-skill",
                "fix-issues",
                "fix-issues-parallel",
                "mez-reference",
                "ship-it",
            ]
        );
        let overridden = catalog.get("ship-it").unwrap();
        assert_eq!(overridden.description, "Project workflow");
        assert_eq!(overridden.source, SkillSource::Project);
    }

    /// Verifies skill front matter parsing still accepts YAML quoted scalars.
    ///
    /// This regression scenario covers the maintained YAML parser replacement
    /// at the skill catalog boundary so descriptions containing punctuation are
    /// preserved when catalog entries are discovered.
    #[test]
    fn skill_catalog_parses_yaml_front_matter_with_replacement_parser() {
        let root = test_temp_root("yaml-front-matter");
        let user_root = root.join("user");
        let directory = user_root.join("skills/review");
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            "---\nname: review\ndescription: \"Review workflow: parser coverage\"\n---\n\nReview body.\n",
        )
        .unwrap();

        let catalog = discover_skill_catalog(Some(&user_root), None);
        let summary = catalog.get("review").unwrap();
        assert_eq!(summary.description, "Review workflow: parser coverage");
        assert_eq!(summary.source, SkillSource::User);
    }

    /// Verifies built-in workflow references are always discoverable
    /// from the effective catalog without requiring user or project files. The
    /// catalog entries should be loadable even though their paths are virtual
    /// built-in paths rather than filesystem paths.
    #[test]
    fn skill_catalog_includes_loadable_builtins() {
        let catalog = discover_skill_catalog(None, None);
        let summary = catalog.get(BUILTIN_CREATE_SKILL_NAME).unwrap();

        assert_eq!(summary.source, SkillSource::Builtin);
        assert!(
            catalog
                .model_catalog_text()
                .contains("- create-skill (builtin)")
        );
        assert!(catalog.structured_json().contains(r#""source":"builtin""#));
        assert!(
            summary
                .path
                .starts_with(PathBuf::from(BUILTIN_SKILL_PATH_PREFIX))
        );
        assert!(catalog.model_catalog_text().contains("- add-doc (builtin)"));
        assert!(
            catalog
                .model_catalog_text()
                .contains("- add-issues (builtin)")
        );
        assert!(
            catalog
                .model_catalog_text()
                .contains("- add-research (builtin)")
        );
        assert!(
            catalog
                .model_catalog_text()
                .contains("- fix-issues (builtin)")
        );

        let document = load_skill_document(summary).unwrap();
        let (front_matter, body) = split_skill_front_matter(&document.text).unwrap();
        assert!(front_matter.contains("name: create-skill"));
        assert!(front_matter.contains("description: Create or modify concise"));
        assert!(body.contains("Create the smallest skill that satisfies the user's intent."));
        assert!(body.contains("User scope: `<config-root>/skills/<skill-name>/SKILL.md`"));
        assert!(body.contains("Default to user scope."));
        assert!(
            document
                .summary
                .description
                .contains("Create or modify concise Mezzanine skills")
        );

        let create_macro_document =
            load_skill_document(catalog.get(BUILTIN_CREATE_MACRO_NAME).unwrap()).unwrap();
        assert!(create_macro_document.text.contains("name: create-macro"));
        assert!(
            create_macro_document
                .text
                .contains("User scope: `<config-root>/macros/<macro-name>/MACRO.md`")
        );
        assert!(create_macro_document.text.contains("## Steps"));
        assert!(create_macro_document.text.contains("regular agent shell"));

        let add_doc_document =
            load_skill_document(catalog.get(BUILTIN_ADD_DOC_SKILL_NAME).unwrap()).unwrap();
        assert!(add_doc_document.text.contains("name: add-doc"));
        assert!(add_doc_document.text.contains("kind` to `documentation`"));
        assert!(add_doc_document.text.contains("readable Markdown"));

        let add_issues_document =
            load_skill_document(catalog.get(BUILTIN_ADD_ISSUES_SKILL_NAME).unwrap()).unwrap();
        assert!(add_issues_document.text.contains("name: add-issues"));
        assert!(
            add_issues_document
                .text
                .contains("future agent to complete the work")
        );
        assert!(
            add_issues_document
                .text
                .contains("a full implementation plan")
        );
        assert!(
            add_issues_document
                .text
                .contains("relevant constraints and validation expectations")
        );
        assert!(
            add_issues_document
                .text
                .contains("Use the local issue-tracker MAAP actions directly")
        );
        assert!(
            add_issues_document
                .text
                .contains("request the `issues` capability before proceeding")
        );
        assert!(add_issues_document.text.contains(
            "add the prerequisite issue first with an empty or already-known `depends_on` list"
        ));
        assert!(add_issues_document.text.contains(
            "only then add the dependent issue in a later action batch using that returned id"
        ));
        assert!(
            add_issues_document
                .text
                .contains("correct the dependency list, and retry `issue_add`")
        );
        assert!(
            add_issues_document
                .text
                .contains("query for a matching issue if the prior result was ambiguous")
        );

        let add_research_document =
            load_skill_document(catalog.get(BUILTIN_ADD_RESEARCH_SKILL_NAME).unwrap()).unwrap();
        assert!(add_research_document.text.contains("name: add-research"));
        assert!(add_research_document.text.contains("kind` to `research`"));
        assert!(
            add_research_document
                .text
                .contains("effectively non-expiring retention horizon")
        );

        let fix_issues_document =
            load_skill_document(catalog.get(BUILTIN_FIX_ISSUES_SKILL_NAME).unwrap()).unwrap();
        assert!(fix_issues_document.text.contains("name: fix-issues"));
        assert_fix_issues_discovery_contract(&fix_issues_document.text);
        assert_fix_issues_scope_contract(&fix_issues_document.text);
        assert!(
            fix_issues_document
                .text
                .contains("Query `in-progress` issues first, then `open` issues")
        );
        assert!(
            fix_issues_document
                .text
                .contains("in-progress issues related to uncommitted changes")
        );
        assert!(
            fix_issues_document
                .text
                .contains("validation steps and results")
        );
        assert!(
            fix_issues_document
                .text
                .contains("Provision exactly one reusable review subagent")
        );
        assert!(
            fix_issues_document
                .text
                .contains("The review subagent must always use a large model")
        );
        assert!(
            fix_issues_document
                .text
                .contains("send it one review assignment via MMP `send_message`")
        );
        assert!(
            fix_issues_document
                .text
                .contains("The reviewer must return its verdict to the requesting main agent via MMP `send_message`")
        );
        assert!(
            fix_issues_document
                .text
                .contains("A successful send only means the assignment was queued")
        );
        assert!(
            fix_issues_document.text.contains(
                "correlated to the assignment when an assignment message id is available"
            )
        );
        assert!(
            fix_issues_document
                .text
                .contains("only while that required substantive reviewer MMP reply is outstanding")
        );
        assert!(fix_issues_document.text.contains(
            "Runtime task-status notifications are not substitutes for reviewer messages"
        ));
        assert!(
            fix_issues_document
                .text
                .contains("close the persistent review agent before producing the final report")
        );
        let reference_document =
            load_skill_document(catalog.get(BUILTIN_MEZ_REFERENCE_SKILL_NAME).unwrap()).unwrap();
        assert!(reference_document.text.contains("name: mez-reference"));
        assert!(reference_document.text.contains("Terminal command index"));
        assert!(
            reference_document
                .text
                .contains("Agent shell slash command index")
        );
        assert!(
            reference_document
                .text
                .contains("Allowed operations: `set`, `unset`, `reset`")
        );
        assert!(reference_document.text.contains("Supported setting paths:"));
        assert!(reference_document.text.contains("Theme color slots:"));
        assert!(
            reference_document
                .text
                .contains("- `theme.colors.agent_prompt_bg`")
        );
        assert!(reference_document.text.contains("Annotated setting paths:"));
        assert!(
            reference_document
                .text
                .contains("| `theme.active` | Switch the active")
        );
        assert!(
            reference_document
                .text
                .contains("| `theme.aliases.<alias>` | Override")
        );
        assert!(
            reference_document
                .text
                .contains("| `model_profiles.<name>.<key>` | Create or adjust")
        );
        assert!(reference_document.text.contains("Value/type"));
        assert!(reference_document.text.contains("Format requirements"));
    }

    /// Verifies filesystem skills can intentionally override the built-in
    /// `create-skill` entry. Built-ins are the lowest-precedence source so
    /// advanced users and trusted projects can customize the authoring workflow.
    #[test]
    fn skill_catalog_allows_user_skill_to_override_builtin_create_skill() {
        let root = test_temp_root("override-builtin");
        let user_root = root.join("user");
        write_skill(
            &user_root.join("skills"),
            "create-skill",
            "Custom skill workflow",
            "Do custom skill work.",
        );

        let catalog = discover_skill_catalog(Some(&user_root), None);
        let summary = catalog.get("create-skill").unwrap();
        let document = load_skill_document(summary).unwrap();

        assert_eq!(summary.source, SkillSource::User);
        assert_eq!(summary.description, "Custom skill workflow");
        assert!(document.text.contains("Do custom skill work."));
    }

    /// Verifies loaded skill context contains the full SKILL.md text and appends
    /// explicit semantic arguments under the required heading.
    #[test]
    fn skill_context_appends_additional_context_heading() {
        let root = test_temp_root("context");
        let user_root = root.join("user");
        write_skill(
            &user_root.join("skills"),
            "review",
            "Review workflow",
            "Do review.",
        );
        let catalog = discover_skill_catalog(Some(&user_root), None);
        let document = load_skill_document(catalog.get("review").unwrap()).unwrap();
        let context = skill_context_text(&document, Some("Focus on tests."));

        assert!(context.contains("name: review"));
        assert!(context.contains("Do review."));
        assert!(context.contains("Invocation state: this skill is already loaded"));
        assert!(context.contains("## Additional context\n\nFocus on tests."));
    }
}
