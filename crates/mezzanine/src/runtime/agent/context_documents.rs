//! Future-turn injection for explicitly enabled persisted context documents.

use super::{ContextBlock, ContextSourceKind, Result, RuntimeSessionService};
use mez_agent::AgentContext;

/// Owned repository inputs for the deferred prompt worker.
pub(crate) struct RuntimePromptContextRead {
    config_root: Option<std::path::PathBuf>,
    working_directory: Option<std::path::PathBuf>,
    pane_directory: Box<dyn FnOnce() -> Option<std::path::PathBuf> + Send>,
    skill_layers: Option<std::sync::Arc<Vec<crate::config::ConfigLayer>>>,
    skill_trust: Option<crate::security::project::ProjectTrustStore>,
    explicit_skill: Option<String>,
    objective_store: Option<crate::storage::transcript::AgentTranscriptStore>,
    conversation: String,
    automatic_objective: Option<String>,
    read_primary_name: bool,
}

/// Immutable additions, not an independently runnable context or turn.
#[derive(Debug, Clone)]
pub(crate) struct RuntimePreparedPromptContextInputs {
    pub(crate) documents: Vec<ContextBlock>,
    pub(crate) objective: Option<String>,
    pub(crate) primary_name: Option<String>,
    pub(crate) skills_available: bool,
    pub(crate) explicit_skill: Option<mez_agent::SkillDocument>,
    pub(crate) project_membership: Option<mez_agent::messaging::ProjectMembership>,
}

impl RuntimePromptContextRead {
    pub(crate) fn execute(self) -> Result<RuntimePreparedPromptContextInputs> {
        let documents = select_context_documents(
            self.config_root.as_deref(),
            self.working_directory.as_deref(),
        )?;
        let objective = self
            .objective_store
            .as_ref()
            .map(|store| store.effective_persisted_objective(&self.conversation))
            .transpose()?
            .flatten()
            .or(self.automatic_objective);
        let primary_name = if self.read_primary_name {
            self.objective_store
                .as_ref()
                .map(|store| store.conversation_primary_display_name(&self.conversation))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let policy = self
            .skill_layers
            .as_ref()
            .map(|layers| crate::config::compose_effective_config(layers))
            .transpose()?
            .as_ref()
            .map(crate::config::skill_discovery_policy)
            .filter(|policy| policy.global != Some(false));
        let (skills_available, explicit_skill) =
            if policy.is_some() || self.explicit_skill.is_some() {
                let provenance = self
                    .skill_trust
                    .as_ref()
                    .zip(self.working_directory.as_deref())
                    .map(|(trust, cwd)| {
                        crate::security::project::resolve_project_trust_provenance(trust, cwd)
                    });
                let catalog = crate::integrations::skills::discover_skill_catalog(
                    self.config_root.as_deref(),
                    provenance.as_ref().and_then(|p| p.trusted_root()),
                );
                let document = self
                    .explicit_skill
                    .as_deref()
                    .map(|name| RuntimeSessionService::read_explicit_prompt_skill(&catalog, name))
                    .transpose()?;
                (
                    policy.is_some_and(|p| !p.project(&catalog).is_empty()),
                    document,
                )
            } else {
                (false, None)
            };
        Ok(RuntimePreparedPromptContextInputs {
            documents,
            objective,
            primary_name,
            skills_available,
            explicit_skill,
            project_membership: (self.pane_directory)()
                .as_deref()
                .and_then(RuntimeSessionService::discover_runtime_message_project_membership),
        })
    }
}

impl RuntimeSessionService {
    pub(crate) fn capture_prompt_context_read(
        &self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) -> RuntimePromptContextRead {
        RuntimePromptContextRead {
            config_root: self.integration.config_root().map(ToOwned::to_owned),
            working_directory: dispatch.working_directory.clone(),
            pane_directory: self.prompt_pane_directory(&dispatch.pane_id),
            skill_layers: (self
                .agent_enabled_actions()
                .contains(mez_agent::AllowedAction::RequestSkills)
                && self
                    .agent_enabled_actions()
                    .contains(mez_agent::AllowedAction::CallSkill)
                && self
                    .agent_shell_store()
                    .get(&dispatch.pane_id)
                    .is_some_and(|s| s.allowed_actions.is_none()))
            .then(|| self.integration.config_layer_snapshot()),
            skill_trust: self.integration.project_trust_store().cloned(),
            explicit_skill: mez_agent::parse_skill_prompt_invocation(&dispatch.prompt)
                .map(|invocation| invocation.name),
            objective_store: if self
                .runtime_agent_conversation_is_ephemeral(&dispatch.conversation_id)
            {
                None
            } else {
                self.persistence.cloned_transcript_store()
            },
            conversation: dispatch.conversation_id.clone(),
            automatic_objective: Self::runtime_agent_objective_from_prompt(&dispatch.prompt),
            read_primary_name: self.agent_shell_store().get(&dispatch.pane_id).is_some_and(
                |session| {
                    !session.ephemeral
                        && session.conversation_kind == mez_agent::AgentConversationKind::Root
                        && session.display_name.is_none()
                        && self
                            .subagent_lineage(&format!("agent-{}", dispatch.pane_id))
                            .is_none()
                },
            ),
        }
    }

    /// Adds a deterministic snapshot of enabled documents to one newly built turn context.
    pub(in crate::runtime) fn apply_persisted_context_documents(
        &self,
        pane_id: &str,
        context: AgentContext,
    ) -> Result<AgentContext> {
        let working_directory = self.agent_effective_working_directory(pane_id);
        let snapshots =
            select_context_documents(self.integration.config_root(), working_directory.as_deref())?;
        Self::apply_prepared_context_documents(context, snapshots)
    }

    pub(in crate::runtime) fn apply_prepared_context_documents(
        context: AgentContext,
        snapshots: Vec<ContextBlock>,
    ) -> Result<AgentContext> {
        if snapshots.is_empty() {
            return Ok(context);
        }
        let context = context.with_task_preludes_before_active_user(snapshots)?;
        context.validate_durable()?;
        Ok(context)
    }
}

fn select_context_documents(
    config_root: Option<&std::path::Path>,
    working_directory: Option<&std::path::Path>,
) -> Result<Vec<ContextBlock>> {
    let Some(config_root) = config_root else {
        return Ok(Vec::new());
    };
    let project =
        crate::security::project::discover_project_root(working_directory.unwrap_or(config_root));
    let store =
        crate::storage::context_documents::ContextDocumentStore::under_config_root(config_root);
    let selection = store.select_enabled_for_project(&project.to_string_lossy())?;
    Ok(selection
        .documents
        .into_iter()
        .map(|document| {
            ContextBlock::task_prelude(
                ContextSourceKind::PersistedContextDocument,
                format!(
                    "persisted context document {} ({})",
                    document.title, document.id
                ),
                document.content,
            )
        })
        .collect())
}
