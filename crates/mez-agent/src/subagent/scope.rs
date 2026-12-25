//! Default deterministic enforcement for declared subagent scopes.
//!
//! Shell effects use the canonical permission classifier and semantic patches
//! use the canonical patch parser. Unknown or privileged effects fail closed.

use std::path::{Component, Path, PathBuf};

use crate::permissions::{
    EffectiveCommandEffects, classify_shell_command,
    classify_shell_command_for_shell_classification,
};
use crate::semantic_patch_planning::apply_patch_touched_paths;

use super::{CooperationMode, SubagentScopeDeclaration, SubagentScopeEnforcement};

/// Whether configured and delegated filesystem paths constrain an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemScopeMode {
    /// No path-list checks; independent cooperation and action checks remain.
    Disabled,
    /// Path lists constrain access, even when the effective grants are empty.
    Enabled,
}

impl FilesystemScopeMode {
    /// Returns whether an operation must apply the current path grants.
    pub const fn filters_paths(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// Canonical stateless enforcer for declared subagent scope.
#[derive(Debug, Clone, Copy)]
pub struct DefaultSubagentScopeEnforcement {
    filter_paths: bool,
}

/// Shared stateless scope enforcer used by agent turn runners.
pub static DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT: DefaultSubagentScopeEnforcement =
    DefaultSubagentScopeEnforcement { filter_paths: true };

impl Default for DefaultSubagentScopeEnforcement {
    fn default() -> Self {
        DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT
    }
}

/// Selects delegated path enforcement separately from cooperation restrictions.
pub fn subagent_scope_enforcement(filter_paths: bool) -> &'static dyn SubagentScopeEnforcement {
    static ROLE_ONLY: DefaultSubagentScopeEnforcement = DefaultSubagentScopeEnforcement {
        filter_paths: false,
    };
    if filter_paths {
        &DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT
    } else {
        &ROLE_ONLY
    }
}

impl SubagentScopeEnforcement for DefaultSubagentScopeEnforcement {
    fn shell_command_violation(
        &self,
        scope: &SubagentScopeDeclaration,
        command: &str,
    ) -> std::result::Result<Option<String>, String> {
        if scope.cooperation_mode == CooperationMode::Unrestricted {
            return Ok(None);
        }
        let effects = classify_shell_command(command, None).map_err(|error| error.to_string())?;
        Ok(effects
            .iter()
            .find_map(|effects| effect_violation(scope, effects, self.filter_paths)))
    }

    fn shell_command_violation_for_shell_classification(
        &self,
        scope: &SubagentScopeDeclaration,
        command: &str,
        shell_classification: &str,
    ) -> std::result::Result<Option<String>, String> {
        if scope.cooperation_mode == CooperationMode::Unrestricted {
            return Ok(None);
        }
        let effects =
            classify_shell_command_for_shell_classification(command, None, shell_classification)
                .map_err(|error| error.to_string())?;
        Ok(effects
            .iter()
            .find_map(|effects| effect_violation(scope, effects, self.filter_paths)))
    }

    fn apply_patch_violation(
        &self,
        scope: &SubagentScopeDeclaration,
        patch: &str,
    ) -> std::result::Result<Option<String>, String> {
        if scope.cooperation_mode == CooperationMode::Unrestricted {
            return Ok(None);
        }
        for path in apply_patch_touched_paths(patch).map_err(|error| error.to_string())? {
            if scope.cooperation_mode == CooperationMode::ExploreOnly {
                return Ok(Some(format!(
                    "explore-only subagent cannot write path `{path}`"
                )));
            }
            if self.filter_paths
                && !path_in_declared_scopes(&scope.current_directory, &path, &scope.write_scopes)
            {
                return Ok(Some(format!(
                    "subagent write path `{path}` is outside declared write scopes"
                )));
            }
        }
        Ok(None)
    }
}

/// Returns a scope violation for one product-classified command effect.
fn effect_violation(
    scope: &SubagentScopeDeclaration,
    effects: &EffectiveCommandEffects,
    filter_paths: bool,
) -> Option<String> {
    if effects.network || effects.credentials || effects.process_control || effects.privilege_change
    {
        return Some(
                "subagent command effects are outside declared scope or cannot be classified; request scope expansion or parent execution".to_string(),
            );
    }
    if filter_paths {
        for path in &effects.reads {
            if !path_in_declared_scopes(&scope.current_directory, path, &scope.read_scopes) {
                return Some(format!(
                    "subagent read path `{path}` is outside declared read scopes"
                ));
            }
        }
    }
    let write_paths = effects
        .writes
        .iter()
        .chain(&effects.creates)
        .chain(&effects.deletes)
        .chain(&effects.touches);
    for path in write_paths {
        if scope.cooperation_mode == CooperationMode::ExploreOnly {
            return Some(format!("explore-only subagent cannot write path `{path}`"));
        }
        if filter_paths
            && !path_in_declared_scopes(&scope.current_directory, path, &scope.write_scopes)
        {
            return Some(format!(
                "subagent write path `{path}` is outside declared write scopes"
            ));
        }
    }
    if effects.destructive && scope.cooperation_mode == CooperationMode::ExploreOnly {
        return Some("explore-only subagent cannot perform destructive actions".to_string());
    }
    None
}

/// Runs the path in declared scopes operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn path_in_declared_scopes(current_directory: &str, path: &str, scopes: &[String]) -> bool {
    if scopes.is_empty() || path == "<unknown>" {
        return false;
    }
    let normalized = normalize_path(current_directory, path);
    scopes
        .iter()
        .map(|scope| normalize_path(current_directory, scope))
        .any(|scope| path_has_prefix(&normalized, &scope))
}

/// Runs the normalize path operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn normalize_path(current_directory: &str, path: &str) -> String {
    let input = Path::new(path);
    let combined = if input.is_absolute() {
        input.to_path_buf()
    } else {
        PathBuf::from(current_directory).join(input)
    };

    let mut normalized = PathBuf::new();
    for component in combined.components() {
        match component {
            Component::RootDir => normalized.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
            Component::Prefix(_) => {}
        }
    }
    if normalized.as_os_str().is_empty() {
        "/".to_string()
    } else {
        normalized.to_string_lossy().into_owned()
    }
}

/// Runs the path has prefix operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn path_has_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}
