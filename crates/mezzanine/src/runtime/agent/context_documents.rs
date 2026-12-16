//! Future-turn injection for explicitly enabled persisted context documents.

use super::{ContextBlock, ContextSourceKind, Result, RuntimeSessionService};
use mez_agent::AgentContext;

/// Owned repository inputs for the deferred prompt worker.
pub(crate) struct RuntimePromptContextRead {
    config_root: Option<std::path::PathBuf>,
    working_directory: Option<std::path::PathBuf>,
    observed_pane_directory: Option<std::path::PathBuf>,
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
        Ok(RuntimePreparedPromptContextInputs {
            documents,
            objective,
            primary_name,
            project_membership: self
                .observed_pane_directory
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
            observed_pane_directory: self.observed_pane_working_directory(&dispatch.pane_id),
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
