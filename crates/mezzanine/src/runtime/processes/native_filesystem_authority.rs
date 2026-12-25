//! Backend-neutral filesystem authority composed by the existing runtime actor.
//!
//! Trust provenance, configured grants, planning and inherited scope intersections
//! remain owned by RuntimeSessionService. This adapter accepts physical cwd only;
//! it never selects shells, forwards environments or probes sandbox executables.

use std::path::Path;

use mez_agent::permissions::PathScopes;
use mez_agent::{AgentTurnRecord, SubagentScopeDeclaration};

use crate::error::{MezError, Result};
use crate::runtime::RuntimeSessionService;
use crate::security::filesystem::host_resolved_path_scopes;

impl RuntimeSessionService {
    /// Computes a native patch boundary without treating disabled confinement as
    /// an empty sandbox grant. The original cwd remains a patch safety limit;
    /// no configured or delegated sandbox path is resolved in policy-only mode.
    pub(crate) fn native_patch_path_boundary(
        &mut self,
        turn: &AgentTurnRecord,
        cwd: &Path,
    ) -> Result<Option<PathScopes>> {
        self.refresh_project_trust_store_from_disk_if_changed()?;
        if let Some(denial) = self.implicit_project_authority_denial_at(turn, cwd, false) {
            return Err(denial);
        }
        if self.agent_planning_enabled(&turn.pane_id)
            || self
                .subagent_scope_declaration_for_turn(turn)
                .is_some_and(|scope| {
                    scope.cooperation_mode == mez_agent::CooperationMode::ExploreOnly
                })
        {
            return Err(MezError::forbidden(
                "native patch requires a write-capable turn",
            ));
        }
        if crate::runtime::config::sandbox_applies_to_policy(
            &self.sandbox_config_for_pane(&turn.pane_id),
            &self.permission_policy_for_turn(turn),
        ) {
            return self.native_filesystem_scopes_for_turn(turn, cwd);
        }
        let cwd = cwd
            .to_str()
            .ok_or_else(|| MezError::invalid_args("native patch cwd is not UTF-8"))?;
        host_resolved_path_scopes(Path::new(cwd), &[], &[cwd.to_string()], &[]).map(Some)
    }

    /// Resolves current turn authority without shell context. The captured cwd
    /// remains the action base, even when inherited paths use another base.
    pub(crate) fn native_filesystem_scopes_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        cwd: &Path,
    ) -> Result<Option<PathScopes>> {
        let child = self.subagent_scope_declaration(&turn.agent_id);
        let (scopes, has_primary_source) =
            self.resolve_effective_host_path_scopes(&turn.pane_id, cwd, child.as_ref())?;
        Ok(has_primary_source.then_some(scopes))
    }

    /// Resolves each configured grant independently for a confined pane.
    /// Unavailable mappings contribute no authority to operations or delegation.
    /// An empty result is a zero-grant boundary, never a host-access request.
    pub(crate) fn effective_host_path_scopes(
        &mut self,
        pane: &str,
        cwd: &Path,
        child: Option<&SubagentScopeDeclaration>,
    ) -> Result<PathScopes> {
        self.resolve_effective_host_path_scopes(pane, cwd, child)
            .map(|(scopes, _)| scopes)
    }

    /// Retains primary source presence independently of the resolved subset.
    fn resolve_effective_host_path_scopes(
        &mut self,
        pane: &str,
        cwd: &Path,
        child: Option<&SubagentScopeDeclaration>,
    ) -> Result<(PathScopes, bool)> {
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let resources = &self.configured_permissions().resources;
        let trust = if resources.has_user_path_scope_declarations() {
            None
        } else {
            self.project_trust_store()
                .map(|store| crate::security::project::resolve_project_trust_provenance(store, cwd))
        };
        let status = crate::runtime::agent::RuntimePrimaryPathScopeStatus::from_resources_and_trust(
            resources, trust,
        );
        let has_withheld_authority = status.denied_project_root.is_some();
        let (reads, writes) = (status.read_scopes, status.write_scopes);
        let has_primary_grants = !reads.is_empty() || !writes.is_empty();
        let has_primary_source = has_withheld_authority || has_primary_grants;
        #[cfg(target_os = "macos")]
        let reads = {
            let mut reads = reads;
            for root in self
                .seatbelt_toolchain_read_scopes_for_pane(pane)
                .into_iter()
                .filter(|_| has_primary_grants)
            {
                // Optional loader reads must not invalidate otherwise authorized
                // project access when this process cannot traverse the host root.
                let accessible = crate::security::filesystem::resolve_host_path(cwd, root)
                    .is_ok_and(|evidence| {
                        evidence.kind == mez_agent::permissions::ResolvedPathKind::Existing
                            && evidence.object_kind
                                == mez_agent::permissions::ResolvedPathObjectKind::Directory
                            && evidence.canonical_path == root
                    });
                if accessible && !reads.iter().any(|scope| scope == root) {
                    reads.push(root.to_string());
                }
            }
            reads
        };
        let mut primary = self.resolve_configured_host_grants(pane, cwd, &reads, &writes)?;
        // Preserve reads of existing writable objects, not absent outputs.
        if self.agent_planning_enabled(pane) {
            primary.read_scopes.retain(|path| {
                !primary.path_evidence.values().any(|evidence| {
                    evidence.canonical_path == *path
                        && evidence.kind == mez_agent::permissions::ResolvedPathKind::CreateTarget
                })
            });
            primary.write_scopes.clear();
        }
        if !has_primary_grants {
            return Ok((primary, has_primary_source));
        }
        let Some(child) = child else {
            return Ok((primary, has_primary_source));
        };
        let child = Self::resolve_inherited_host_path_scopes(child, cwd)?;
        child
            .intersection(&primary)
            .map(|scopes| (scopes, has_primary_source))
            .map_err(|error| MezError::invalid_state(error.message()))
    }

    /// Resolves independent grants on the qualified physical base. Unavailable
    /// mappings do not grant their containing directory or affect other paths.
    fn resolve_configured_host_grants(
        &mut self,
        pane: &str,
        cwd: &Path,
        read_requests: &[String],
        write_requests: &[String],
    ) -> Result<PathScopes> {
        use crate::security::filesystem::resolve_host_path;
        use mez_agent::permissions::{ResolvedPathKind, ResolvedPathObjectKind};

        let base = resolve_host_path(cwd, ".")?;
        if base.kind != ResolvedPathKind::Existing
            || base.object_kind != ResolvedPathObjectKind::Directory
            || Path::new(&base.canonical_path) != cwd
        {
            return Err(MezError::conflict(
                "filesystem grant working directory changed",
            ));
        }
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        let mut evidence = std::collections::BTreeMap::new();
        for (requests, grants, write) in [
            (read_requests, &mut reads, false),
            (write_requests, &mut writes, true),
        ] {
            for request in requests {
                match resolve_host_path(cwd, request) {
                    Ok(path) if write || path.kind == ResolvedPathKind::Existing => {
                        grants.push(path.canonical_path.clone());
                        evidence.insert(request.clone(), path);
                    }
                    _ => self.append_sandbox_mapping_warning_once(
                        pane,
                        &format!("host-grant:{write}:{request}"),
                        &format!("path `{request}` (unavailable for filesystem filtering)"),
                    )?,
                }
            }
        }
        PathScopes::try_host_resolved_with_evidence(base.canonical_path, reads, writes, evidence)
            .map_err(|error| MezError::invalid_state(error.message()))
    }

    /// Revalidates a delegated physical ceiling without granting a replacement
    /// symlink target. Relative legacy declarations retain their original base.
    pub(crate) fn resolve_inherited_host_path_scopes(
        child: &SubagentScopeDeclaration,
        operation_cwd: &Path,
    ) -> Result<PathScopes> {
        use crate::security::filesystem::resolve_host_path;
        use mez_agent::permissions::ResolvedPathKind;

        let has_relative_grants = child
            .read_scopes
            .iter()
            .chain(&child.write_scopes)
            .any(|path| !Path::new(path).is_absolute());
        let cwd = if has_relative_grants {
            Path::new(&child.current_directory)
        } else {
            operation_cwd
        };
        let mut reads = Vec::new();
        for path in Self::independent_inherited_reads(child) {
            let evidence = resolve_host_path(cwd, &path)?;
            if Path::new(&path).is_absolute() && evidence.canonical_path != path {
                return Err(MezError::conflict(
                    "delegated physical path resolved to a different target",
                ));
            }
            if evidence.kind == ResolvedPathKind::Existing {
                reads.push(path);
            }
        }
        let scopes = host_resolved_path_scopes(cwd, &reads, &child.write_scopes, &[])?;
        Self::validate_inherited_path_resolution(child, &scopes)?;
        Ok(scopes)
    }

    /// Exact writable paths already imply reads in PathScopes. Resolve them
    /// on the write axis so a valid, not-yet-created target stays delegable.
    pub(crate) fn independent_inherited_reads(child: &SubagentScopeDeclaration) -> Vec<String> {
        child
            .read_scopes
            .iter()
            .filter(|path| !child.write_scopes.contains(path))
            .cloned()
            .collect()
    }

    /// A physically rooted child declaration is a ceiling, not a new request
    /// to follow a changed path. Missing evidence may omit, but never add, a grant.
    pub(crate) fn validate_inherited_path_resolution(
        child: &SubagentScopeDeclaration,
        scopes: &PathScopes,
    ) -> Result<()> {
        for path in child.read_scopes.iter().chain(&child.write_scopes) {
            if Path::new(path).is_absolute()
                && scopes
                    .path_evidence
                    .get(path)
                    .is_some_and(|evidence| evidence.canonical_path != *path)
            {
                return Err(MezError::conflict(
                    "delegated physical path resolved to a different target",
                ));
            }
        }
        Ok(())
    }
}
