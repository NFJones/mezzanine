//! Agent-shell record-browser commands for issues and memories.
//!
//! This module wires the reusable runtime record-browser model to concrete
//! issue and memory stores. It keeps query parsing, record adaptation, and
//! save-to-file behavior close to the live slash-command runtime while leaving
//! the browser state itself backend-agnostic.

use super::activity::read_activity_browser;
use super::{
    AgentShellCommandOutcome, MezError, Result, RuntimeSessionService, json_escape,
    parse_slash_command, runtime_remember_scope_display,
};
use crate::runtime::commands::issues;
use crate::runtime::service_state::RuntimeRecordBrowserOverlaySource;
use mez_agent::memory::{
    MemorySearchRequest, kind_name, parse_kind, parse_state, source_name, state_name,
};
use mez_mux::record_browser::{
    RecordBrowser, RecordBrowserFilterChoice, RecordBrowserFilterField, RecordBrowserRecord,
};
use std::{fs, path::PathBuf};

const DEFAULT_SHOW_RECORD_LIMIT: usize = 100;

#[cfg(test)]
mod timestamp_tests;

impl RuntimeSessionService {
    /// Executes `/show-approvals` by projecting the live pending queue into the
    /// shared retained record browser.
    pub(super) fn execute_agent_shell_show_approvals_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let browser = runtime_agent_approval_browser(
            self.blocked_approvals()
                .pending()
                .into_iter()
                .cloned()
                .collect(),
            runtime_agent_approval_args(input)?.as_deref(),
        )?;
        let page = browser.render_page();
        self.register_pending_record_browser_overlay(
            pane_id,
            "show-approvals",
            browser,
            Some(RuntimeRecordBrowserOverlaySource::Approvals),
        );
        Ok(AgentShellCommandOutcome::Display {
            command: "show-approvals".to_string(),
            body: page.raw_markdown,
        })
    }

    /// Builds a deterministic session-wide browser for pending approvals.
    pub(crate) fn approval_record_browser(&self) -> Result<RecordBrowser> {
        runtime_agent_approval_browser(
            self.blocked_approvals()
                .pending()
                .into_iter()
                .cloned()
                .collect(),
            None,
        )
    }

    /// Executes `/show-context` for the active pane conversation.
    pub(super) fn execute_agent_shell_show_context_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let slash = parse_slash_command(input)?.ok_or_else(|| {
            MezError::invalid_args("show-context command must be a slash command")
        })?;
        if slash.args.split_whitespace().next() == Some("activity") {
            let session = self.agent_shell_store().get(pane_id).ok_or_else(|| {
                MezError::invalid_state("activity requires an active pane session")
            })?;
            let store = self
                .persistence
                .cloned_transcript_store()
                .ok_or_else(|| MezError::invalid_state("activity requires transcript storage"))?;
            let read = read_activity_browser(&store, &session.session_id, pane_id, &slash.args)?;
            self.register_pending_record_browser_overlay(
                pane_id,
                "show-context",
                read.browser,
                None,
            );
            return Ok(AgentShellCommandOutcome::Display {
                command: "show-context".to_string(),
                body: read.markdown,
            });
        }
        let args = slash.args.split_whitespace().collect::<Vec<_>>();
        if args.len() > 1 {
            return Err(MezError::invalid_args(
                "show-context accepts at most one transcript sequence",
            ));
        }
        let detail_sequence = args
            .first()
            .map(|value| {
                value.parse::<u64>().map_err(|_| {
                    MezError::invalid_args("show-context transcript sequence must be an integer")
                })
            })
            .transpose()?;
        let conversation_id = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
            .ok_or_else(|| {
                MezError::invalid_state("show-context requires an active pane session")
            })?;
        let mut browser = self.context_record_browser(&conversation_id, pane_id)?;
        if let Some(sequence) = detail_sequence {
            if !browser.set_active_record_id(&sequence.to_string()) {
                return Err(MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "context entry was not found in the active pane",
                ));
            }
            browser.apply_action(mez_mux::record_browser::RecordBrowserAction::OpenActive)?;
        }
        let source = Some(RuntimeRecordBrowserOverlaySource::Context {
            conversation_id,
            pane_id: pane_id.to_string(),
        });
        let page = browser.render_page();
        self.register_pending_record_browser_overlay(pane_id, "show-context", browser, source);
        Ok(AgentShellCommandOutcome::Display {
            command: "show-context".to_string(),
            body: page.raw_markdown,
        })
    }

    /// Loads one pane conversation into the shared record browser.
    fn context_record_browser(
        &self,
        conversation_id: &str,
        pane_id: &str,
    ) -> Result<RecordBrowser> {
        let store = self
            .persistence
            .cloned_transcript_store()
            .ok_or_else(|| MezError::invalid_state("show-context requires transcript storage"))?;
        Self::read_context_browser_for_refresh(&store, conversation_id, pane_id)
    }

    /// Deletes one selected record through its retained backend source and
    /// returns a refreshed browser with a valid active selection.
    ///
    /// Returns `None` when the delete claimed its page in the overlay refresh
    /// lane: the saved-session picker rebuilds its catalog off the actor, so the
    /// caller installs nothing and the lane completion does.
    pub(crate) fn delete_record_browser_entry(
        &mut self,
        source: &RuntimeRecordBrowserOverlaySource,
        record_id: &str,
        active_index: usize,
    ) -> Result<Option<RecordBrowser>> {
        let browser = match source {
            RuntimeRecordBrowserOverlaySource::TerminalWindows { .. }
            | RuntimeRecordBrowserOverlaySource::Themes { .. }
            | RuntimeRecordBrowserOverlaySource::Agents { .. } => {
                return Err(MezError::invalid_state(
                    "terminal catalog records cannot be deleted",
                ));
            }
            RuntimeRecordBrowserOverlaySource::Approvals => {
                return Err(MezError::invalid_state(
                    "approval browser records cannot be deleted",
                ));
            }
            RuntimeRecordBrowserOverlaySource::SavedSessions { lifecycle, .. } => {
                if self
                    .agent_shell_store()
                    .sessions()
                    .any(|session| !session.ephemeral && session.session_id == record_id)
                {
                    return Err(MezError::invalid_state(
                        "cannot delete an active agent session; switch or clear its pane first",
                    ));
                }
                let store = self
                    .persistence
                    .cloned_transcript_store()
                    .ok_or_else(|| MezError::invalid_state("resume requires transcript storage"))?;
                let deleted = match lifecycle {
                    crate::storage::transcript::SavedSessionLifecycleFilter::Active => {
                        store.delete(record_id)?
                    }
                    crate::storage::transcript::SavedSessionLifecycleFilter::Archived => {
                        store.delete_archived_session(record_id)?
                    }
                };
                if !deleted {
                    return Err(MezError::new(
                        crate::error::MezErrorKind::NotFound,
                        "saved session was already deleted",
                    ));
                }
                self.invalidate_agent_prompt_selector_extra_candidates();
                self.begin_record_browser_delete_claim(active_index)?;
                return Ok(None);
            }
            RuntimeRecordBrowserOverlaySource::Personalities { .. } => {
                return Err(MezError::invalid_state(
                    "personality browser records cannot be deleted",
                ));
            }
            RuntimeRecordBrowserOverlaySource::Context {
                conversation_id,
                pane_id,
            } => {
                self.delete_context_browser_entry(conversation_id, pane_id, record_id)?;
                if self
                    .begin_record_browser_delete_claim(active_index)?
                    .is_some()
                {
                    return Ok(None);
                }
                Some(self.context_record_browser(conversation_id, pane_id)?)
            }
            RuntimeRecordBrowserOverlaySource::Issues {
                project_glob,
                kind,
                state,
                active_only,
                text,
                limit,
                ..
            } => {
                let config_root = self
                    .integration
                    .config_root()
                    .map(|path| path.to_path_buf())
                    .ok_or_else(|| {
                        MezError::config("show-issues requires a configured config root")
                    })?;
                let store = crate::storage::issues::IssueStore::from_database_path(
                    issues::runtime_issue_database_path(self, &config_root),
                );
                let query = mez_agent::issues::IssueBrowserQuery::new(
                    project_glob.clone(),
                    *kind,
                    *state,
                    text.clone(),
                    Some(*limit),
                )?
                .excluding_resolved_if(*active_only);
                let record = store
                    .query_issue_browser(&query)?
                    .into_iter()
                    .find(|record| record.id == record_id)
                    .ok_or_else(|| {
                        MezError::new(
                            crate::error::MezErrorKind::NotFound,
                            "issue browser record was not found",
                        )
                    })?;
                if !store.delete_issue(record.project, record.id)?.deleted {
                    return Err(MezError::new(
                        crate::error::MezErrorKind::NotFound,
                        "issue browser record was already deleted",
                    ));
                }
                self.invalidate_agent_prompt_selector_extra_candidates();
                if self
                    .begin_record_browser_delete_claim(active_index)?
                    .is_some()
                {
                    return Ok(None);
                }
                Some(self.refresh_record_browser_overlay_source(source)?)
            }
            RuntimeRecordBrowserOverlaySource::Memories { .. } => {
                let config_root = self.integration.config_root().ok_or_else(|| {
                    MezError::invalid_state(
                        "show-memories requires a configured Mezzanine config root",
                    )
                })?;
                let store =
                    crate::storage::memory::PersistentMemoryStore::under_config_root(config_root);
                if !store.delete(record_id)? {
                    return Err(MezError::new(
                        crate::error::MezErrorKind::NotFound,
                        "memory browser record was already deleted",
                    ));
                }
                if self
                    .begin_record_browser_delete_claim(active_index)?
                    .is_some()
                {
                    return Ok(None);
                }
                Some(self.refresh_record_browser_overlay_source(source)?)
            }
        };
        let Some(mut browser) = browser else {
            return Ok(None);
        };
        browser.set_active_index(active_index);
        Ok(Some(browser))
    }

    /// Clears one saved conversation name through its store.
    ///
    /// The page refresh that follows runs in the overlay refresh lane, so this
    /// keeps only the store mutation and the selector invalidation. Unnamed
    /// conversations are an idempotent no-op, and the refreshed page keeps the
    /// same conversation selected even when removing its name moves it from the
    /// named partition into the ordinary activity ordering.
    pub(crate) fn clear_saved_session_name(&mut self, record_id: &str) -> Result<()> {
        let store = self
            .persistence
            .cloned_transcript_store()
            .ok_or_else(|| MezError::invalid_state("resume requires transcript storage"))?;
        store.clear_session_name(record_id)?;
        self.set_composer_manual_title(record_id, None);
        self.invalidate_agent_prompt_selector_extra_candidates();
        Ok(())
    }

    /// Deletes one pane-owned transcript record through its store.
    ///
    /// The page refresh that follows runs in the overlay refresh lane, so this
    /// keeps only the deletion and the retained-entry bookkeeping.
    fn delete_context_browser_entry(
        &mut self,
        conversation_id: &str,
        pane_id: &str,
        record_id: &str,
    ) -> Result<()> {
        let sequence = record_id.parse::<u64>().map_err(|_| {
            MezError::invalid_args("context browser record id must be a transcript sequence")
        })?;
        let store = self
            .persistence
            .cloned_transcript_store()
            .ok_or_else(|| MezError::invalid_state("show-context requires transcript storage"))?;
        let entries = store.inspect(conversation_id)?;
        let entry_index = entries
            .iter()
            .position(|entry| entry.sequence == sequence && entry.pane_id == pane_id)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "context entry was not found in the active pane",
                )
            })?;
        let session = self
            .agent_shell_store()
            .get(pane_id)
            .ok_or_else(|| MezError::invalid_state("context deletion session unavailable"))?;
        let transcript_entries = session.transcript_entries;
        let transcript_high_water = session.transcript_high_water;
        let retained_start = entries
            .len()
            .saturating_sub(usize::try_from(transcript_entries).unwrap_or(usize::MAX));
        if !store.delete_entry(conversation_id, sequence)? {
            return Err(MezError::new(
                crate::error::MezErrorKind::NotFound,
                "context entry was already deleted",
            ));
        }
        // Uncompacted deletion renumbers the archive; both domains must follow
        // that existing rewrite. Compacted archives reject deletion in storage.
        self.agent_shell_store_mut().restore_transcript_position(
            pane_id,
            mez_agent::AgentTranscriptPosition {
                logical_high_water: transcript_high_water.saturating_sub(1),
                active_raw_entries: transcript_entries
                    .saturating_sub(u64::from(entry_index >= retained_start)),
            },
        )?;
        Ok(())
    }

    /// Executes `/show-issues` by querying issue records and rendering browser Markdown.
    pub(super) fn execute_agent_shell_show_issues_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        if !issues::runtime_issues_enabled(self) {
            return Err(MezError::invalid_args(
                "show-issues requires issues.enabled to be true",
            ));
        }
        let Some(config_root) = self
            .integration
            .config_root()
            .map(|path| path.to_path_buf())
        else {
            return Err(MezError::config(
                "show-issues requires a configured config root",
            ));
        };
        let working_directory = self
            .agent_effective_working_directory(pane_id)
            .unwrap_or_else(|| config_root.clone());
        let current_project =
            crate::storage::issues::project_key_for_working_directory(working_directory);
        let read = read_issue_browser(
            issues::runtime_issue_database_path(self, &config_root),
            current_project,
            input,
        )?;
        if let Some(path) = read.save_path {
            return self.save_record_browser_page(pane_id, "show-issues", path, read.markdown);
        }
        self.register_pending_record_browser_overlay(
            pane_id,
            "show-issues",
            read.browser,
            read.source,
        );
        Ok(AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: read.markdown,
        })
    }

    /// Executes `/show-memories` by querying persistent memory and rendering browser Markdown.
    pub(super) fn execute_agent_shell_show_memories_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        if !self.runtime_persistent_memory_enabled() {
            return Err(MezError::invalid_state(
                "show-memories requires persistent memory to be enabled; run /memory on first",
            ));
        }
        let Some(config_root) = self
            .integration
            .config_root()
            .map(|path| path.to_path_buf())
        else {
            return Err(MezError::invalid_state(
                "show-memories requires a configured Mezzanine config root",
            ));
        };
        let read = read_memory_browser(
            config_root,
            self.runtime_remember_scope_for_pane(pane_id),
            input,
        )?;
        if let Some(path) = read.save_path {
            return self.save_record_browser_page(pane_id, "show-memories", path, read.markdown);
        }
        self.register_pending_record_browser_overlay(
            pane_id,
            "show-memories",
            read.browser,
            read.source,
        );
        Ok(AgentShellCommandOutcome::Display {
            command: "show-memories".to_string(),
            body: read.markdown,
        })
    }

    fn save_record_browser_page(
        &self,
        pane_id: &str,
        command: &str,
        path: String,
        markdown: String,
    ) -> Result<AgentShellCommandOutcome> {
        let destination = record_browser_save_destination(self, pane_id, &path);
        fs::write(&destination, markdown)?;
        let visibility = self.agent_shell_visibility_for_pane(pane_id)?;
        Ok(AgentShellCommandOutcome::Mutated {
            command: command.to_string(),
            body: format!(
                "{} saved path={}",
                command,
                json_escape(&destination.to_string_lossy())
            ),
            visibility,
        })
    }

    /// Refreshes a retained record-browser overlay from its backend query context.
    pub(crate) fn refresh_record_browser_overlay_source(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> Result<RecordBrowser> {
        match source {
            RuntimeRecordBrowserOverlaySource::Agents { .. } => Err(MezError::invalid_state(
                "administrative catalogs refresh through their live owner",
            )),
            RuntimeRecordBrowserOverlaySource::Themes { .. } => self.theme_record_browser(),
            RuntimeRecordBrowserOverlaySource::TerminalWindows { .. } => {
                self.terminal_window_record_browser()
            }
            RuntimeRecordBrowserOverlaySource::Approvals => self.approval_record_browser(),
            RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory,
                default_directory,
                lifecycle,
                include_subagents,
                search,
                anchor,
                limit,
                ..
            } => {
                // The shared saved-session builder already applies the same scope
                // indicator and directory-conditional scope toggle as the `/resume`
                // open path, and the shared capability keeps a picker's toggle after
                // `a` switches to the unbounded scope.
                let mut browser = self.saved_sessions_record_browser_for_query(
                    directory.as_deref(),
                    *lifecycle,
                    *include_subagents,
                    search.as_deref(),
                    anchor.clone(),
                    *limit,
                )?;
                super::resume::apply_saved_session_scope_capability(
                    &mut browser,
                    directory.as_deref(),
                    default_directory.as_deref(),
                );
                Ok(browser)
            }
            RuntimeRecordBrowserOverlaySource::Personalities { pane_id } => {
                self.personality_record_browser(pane_id)
            }
            RuntimeRecordBrowserOverlaySource::Context {
                conversation_id,
                pane_id,
            } => self.context_record_browser(conversation_id, pane_id),
            RuntimeRecordBrowserOverlaySource::Issues { .. } => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(|path| path.to_path_buf())
                else {
                    return Err(MezError::config(
                        "show-issues requires a configured config root",
                    ));
                };
                Self::read_issue_browser_for_refresh(
                    issues::runtime_issue_database_path(self, &config_root),
                    source,
                )
            }
            RuntimeRecordBrowserOverlaySource::Memories { .. } => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(|path| path.to_path_buf())
                else {
                    return Err(MezError::invalid_state(
                        "show-memories requires a configured Mezzanine config root",
                    ));
                };
                Self::read_memory_browser_for_refresh(config_root, source)
            }
        }
    }

    /// Reads one pane's context browser off actor ownership.
    pub(crate) fn read_context_browser_for_refresh(
        store: &crate::storage::transcript::AgentTranscriptStore,
        conversation_id: &str,
        pane_id: &str,
    ) -> Result<RecordBrowser> {
        let entries = match store.inspect(conversation_id) {
            Ok(entries) => entries,
            Err(error)
                if crate::error::MezErrorKind::from(error.kind())
                    == crate::error::MezErrorKind::NotFound =>
            {
                Vec::new()
            }
            Err(error) => return Err(error.into()),
        };
        let mut browser = RecordBrowser::new(
            "Context",
            entries
                .into_iter()
                .filter(|entry| entry.pane_id == pane_id)
                .map(context_browser_record)
                .collect(),
            Vec::new(),
        )?;
        browser.enable_deletion();
        configure_context_record_browser(&mut browser);
        Ok(browser)
    }

    /// Reads the issue browser for one overlay source off actor ownership.
    ///
    /// The actor arm resolves the database location from live config and then
    /// calls this, so the inline refresh and a deferred worker rebuild cannot drift
    /// apart in how they filter or format issue rows.
    pub(crate) fn read_issue_browser_for_refresh(
        database_path: crate::storage::issues::IssueDatabasePath,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> Result<RecordBrowser> {
        let RuntimeRecordBrowserOverlaySource::Issues {
            project_glob,
            kind,
            state,
            active_only,
            text,
            limit,
            ..
        } = source
        else {
            return Err(MezError::invalid_state(
                "issue overlay refresh requires an issue source",
            ));
        };
        let store = crate::storage::issues::IssueStore::from_database_path(database_path);
        let query = mez_agent::issues::IssueBrowserQuery::new(
            project_glob.clone(),
            *kind,
            *state,
            text.clone(),
            Some(*limit),
        )?
        .excluding_resolved_if(*active_only);
        let mut browser = RecordBrowser::new(
            "Issues",
            store
                .query_issue_browser(&query)?
                .into_iter()
                .map(issue_browser_record)
                .collect(),
            issue_kind_filter_choices(),
        )?;
        browser.enable_deletion();
        configure_issue_record_browser(&mut browser, state.is_none());
        browser.set_kind_filter_value(kind.map(|kind| kind.as_str().to_string()))?;
        set_record_browser_scope_indicator(&mut browser, source);
        Ok(browser)
    }

    /// Reads the memory browser for one overlay source off actor ownership.
    pub(crate) fn read_memory_browser_for_refresh(
        config_root: std::path::PathBuf,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> Result<RecordBrowser> {
        let RuntimeRecordBrowserOverlaySource::Memories {
            scope,
            kind,
            state,
            text,
            limit,
            ..
        } = source
        else {
            return Err(MezError::invalid_state(
                "memory overlay refresh requires a memory source",
            ));
        };
        let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
        let mut browser = RecordBrowser::new(
            "Memories",
            store
                .search(&MemorySearchRequest {
                    query: text.clone(),
                    scope: scope.clone(),
                    kind: *kind,
                    state: *state,
                    source: None,
                    limit: *limit,
                })?
                .into_iter()
                .map(|result| memory_browser_record(result.record))
                .collect(),
            memory_kind_filter_choices(),
        )?;
        browser.enable_deletion();
        configure_memory_record_browser(&mut browser);
        browser.set_kind_filter_value(kind.map(|kind| kind_name(kind).to_string()))?;
        set_record_browser_scope_indicator(&mut browser, source);
        Ok(browser)
    }

    /// Refreshes a bounded saved-session page around one selected UUID.
    ///
    /// The inclusive keyset anchor keeps the row selected when it still
    /// matches changed scope or search filters. If no rows exist before the
    /// cursor under the new filters, the query falls back to the first page.
    pub(crate) fn refresh_saved_session_browser_preserving(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
        record_id: Option<&str>,
    ) -> Result<(RuntimeRecordBrowserOverlaySource, RecordBrowser)> {
        let mut first_page = source.clone();
        if let RuntimeRecordBrowserOverlaySource::SavedSessions { anchor, .. } = &mut first_page {
            *anchor = None;
        }
        let mut browser = self.refresh_record_browser_overlay_source(&first_page)?;
        if let Some(record_id) = record_id
            && browser.set_active_record_id(record_id)
        {
            return Ok((first_page, browser));
        }

        let mut anchored = first_page;
        if let Some(record_id) = record_id {
            let store = self
                .persistence
                .transcript_store()
                .ok_or_else(|| MezError::invalid_state("resume requires transcript storage"))?;
            if let Some(session) = store.saved_session(record_id)?
                && let RuntimeRecordBrowserOverlaySource::SavedSessions { anchor, .. } =
                    &mut anchored
            {
                *anchor = Some(crate::storage::transcript::SavedSessionPageAnchor::At(
                    crate::storage::transcript::SavedSessionCursor::from_session(&session),
                ));
            }
        }
        browser = self.refresh_record_browser_overlay_source(&anchored)?;
        if let Some(record_id) = record_id
            && browser.set_active_record_id(record_id)
        {
            return Ok((anchored, browser));
        }
        if let RuntimeRecordBrowserOverlaySource::SavedSessions { anchor, .. } = &mut anchored {
            *anchor = None;
            browser = self.refresh_record_browser_overlay_source(&anchored)?;
        }
        Ok((anchored, browser))
    }

    /// Toggles a retained record browser between its default and global scope.
    pub(crate) fn record_browser_source_toggled_scope(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> RuntimeRecordBrowserOverlaySource {
        match source {
            RuntimeRecordBrowserOverlaySource::Agents { .. } => source.clone(),
            RuntimeRecordBrowserOverlaySource::Themes { .. } => source.clone(),
            RuntimeRecordBrowserOverlaySource::TerminalWindows { .. } => source.clone(),
            RuntimeRecordBrowserOverlaySource::Approvals => source.clone(),
            RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory,
                default_directory,
                lifecycle,
                include_subagents,
                search,
                limit,
                ..
            } => RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory: if directory.is_some() {
                    None
                } else {
                    default_directory.clone()
                },
                default_directory: default_directory.clone(),
                lifecycle: *lifecycle,
                include_subagents: *include_subagents,
                search: search.clone(),
                anchor: None,
                limit: *limit,
            },
            RuntimeRecordBrowserOverlaySource::Personalities { .. } => source.clone(),
            RuntimeRecordBrowserOverlaySource::Context { .. } => source.clone(),
            RuntimeRecordBrowserOverlaySource::Issues {
                project_glob,
                default_project_glob,
                kind,
                state,
                active_only,
                text,
                limit,
            } => RuntimeRecordBrowserOverlaySource::Issues {
                project_glob: if project_glob.is_some() {
                    None
                } else {
                    default_project_glob.clone()
                },
                default_project_glob: default_project_glob.clone(),
                kind: *kind,
                state: *state,
                active_only: *active_only,
                text: text.clone(),
                limit: *limit,
            },
            RuntimeRecordBrowserOverlaySource::Memories {
                scope,
                default_scope,
                kind,
                state,
                text,
                limit,
            } => RuntimeRecordBrowserOverlaySource::Memories {
                scope: if scope.is_some() {
                    None
                } else {
                    default_scope.clone()
                },
                default_scope: default_scope.clone(),
                kind: *kind,
                state: *state,
                text: text.clone(),
                limit: *limit,
            },
        }
    }

    /// Toggles delegated child conversations in the saved-session browser.
    pub(crate) fn record_browser_source_toggled_subagents(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> RuntimeRecordBrowserOverlaySource {
        match source {
            RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory,
                default_directory,
                lifecycle,
                include_subagents,
                search,
                limit,
                ..
            } => RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory: directory.clone(),
                default_directory: default_directory.clone(),
                lifecycle: *lifecycle,
                include_subagents: !include_subagents,
                search: search.clone(),
                anchor: None,
                limit: *limit,
            },
            _ => source.clone(),
        }
    }

    /// Toggles saved conversations between active and archived lifecycle partitions.
    pub(crate) fn record_browser_source_toggled_session_lifecycle(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> RuntimeRecordBrowserOverlaySource {
        match source {
            RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory,
                default_directory,
                lifecycle,
                include_subagents,
                search,
                limit,
                ..
            } => RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory: directory.clone(),
                default_directory: default_directory.clone(),
                lifecycle: match lifecycle {
                    crate::storage::transcript::SavedSessionLifecycleFilter::Active => {
                        crate::storage::transcript::SavedSessionLifecycleFilter::Archived
                    }
                    crate::storage::transcript::SavedSessionLifecycleFilter::Archived => {
                        crate::storage::transcript::SavedSessionLifecycleFilter::Active
                    }
                },
                include_subagents: *include_subagents,
                search: search.clone(),
                anchor: None,
                limit: *limit,
            },
            _ => source.clone(),
        }
    }

    /// Toggles implicit issue browsers between active work and closed issues.
    pub(crate) fn record_browser_source_toggled_closed_issues(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
    ) -> RuntimeRecordBrowserOverlaySource {
        match source {
            RuntimeRecordBrowserOverlaySource::Issues {
                project_glob,
                default_project_glob,
                kind,
                state: None,
                active_only,
                text,
                limit,
            } => RuntimeRecordBrowserOverlaySource::Issues {
                project_glob: project_glob.clone(),
                default_project_glob: default_project_glob.clone(),
                kind: *kind,
                state: None,
                active_only: !active_only,
                text: text.clone(),
                limit: *limit,
            },
            _ => source.clone(),
        }
    }

    /// Returns a retained browser source updated for one submitted modal filter.
    pub(crate) fn record_browser_source_with_filter(
        &self,
        source: &RuntimeRecordBrowserOverlaySource,
        field: RecordBrowserFilterField,
        value: &str,
    ) -> Result<RuntimeRecordBrowserOverlaySource> {
        let value = value.trim();
        match source {
            RuntimeRecordBrowserOverlaySource::Agents { .. } => Ok(source.clone()),
            RuntimeRecordBrowserOverlaySource::Themes { .. } => Ok(source.clone()),
            RuntimeRecordBrowserOverlaySource::TerminalWindows { .. } => Ok(source.clone()),
            RuntimeRecordBrowserOverlaySource::Approvals => Ok(source.clone()),
            RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory,
                default_directory,
                lifecycle,
                include_subagents,
                search,
                limit,
                ..
            } => Ok(RuntimeRecordBrowserOverlaySource::SavedSessions {
                directory: directory.clone(),
                default_directory: default_directory.clone(),
                lifecycle: *lifecycle,
                include_subagents: *include_subagents,
                search: if field == RecordBrowserFilterField::Text {
                    (!value.is_empty()).then(|| value.to_string())
                } else {
                    search.clone()
                },
                anchor: None,
                limit: *limit,
            }),
            RuntimeRecordBrowserOverlaySource::Personalities { .. } => Ok(source.clone()),
            RuntimeRecordBrowserOverlaySource::Context { .. } => Ok(source.clone()),
            RuntimeRecordBrowserOverlaySource::Issues {
                project_glob,
                default_project_glob,
                kind,
                state,
                active_only,
                text,
                limit,
            } => Ok(RuntimeRecordBrowserOverlaySource::Issues {
                project_glob: if field == RecordBrowserFilterField::ProjectGlob {
                    (!value.is_empty()).then(|| value.to_string())
                } else {
                    project_glob.clone()
                },
                default_project_glob: default_project_glob.clone(),
                kind: if field == RecordBrowserFilterField::Kind {
                    (!value.is_empty())
                        .then(|| mez_agent::issues::IssueKind::parse(value))
                        .transpose()?
                } else {
                    *kind
                },
                state: *state,
                active_only: *active_only,
                text: if field == RecordBrowserFilterField::Text {
                    (!value.is_empty()).then(|| value.to_string())
                } else {
                    text.clone()
                },
                limit: *limit,
            }),
            RuntimeRecordBrowserOverlaySource::Memories {
                scope,
                default_scope,
                kind,
                state,
                text,
                limit,
            } => Ok(RuntimeRecordBrowserOverlaySource::Memories {
                scope: if field == RecordBrowserFilterField::ProjectGlob {
                    if value.is_empty() {
                        None
                    } else if value == "global" {
                        Some(mez_agent::memory::MemoryScope::Global)
                    } else {
                        Some(mez_agent::memory::MemoryScope::Project {
                            root: value.to_string(),
                        })
                    }
                } else {
                    scope.clone()
                },
                default_scope: default_scope.clone(),
                kind: if field == RecordBrowserFilterField::Kind {
                    (!value.is_empty())
                        .then(|| parse_kind(value).map_err(MezError::from))
                        .transpose()?
                } else {
                    *kind
                },
                state: *state,
                text: if field == RecordBrowserFilterField::Text {
                    (!value.is_empty()).then(|| value.to_string())
                } else {
                    text.clone()
                },
                limit: *limit,
            }),
        }
    }

    /// Writes retained record-browser Markdown using pane-relative path rules.
    pub(crate) fn save_record_browser_overlay_markdown(
        &self,
        pane_id: &str,
        path: &str,
        markdown: String,
    ) -> Result<PathBuf> {
        let destination = record_browser_save_destination(self, pane_id, path);
        fs::write(&destination, markdown)?;
        Ok(destination)
    }
}

/// Applies the table presentation shared by transcript browser construction paths.
fn configure_context_record_browser(browser: &mut RecordBrowser) {
    browser.enable_primary_edit();
    browser.set_table_id_column("Sequence");
    browser.set_table_columns_with_labels(vec![
        ("Summary".to_string(), "summary".to_string()),
        ("Role".to_string(), "role".to_string()),
        ("Turn".to_string(), "turn_id".to_string()),
        ("Agent".to_string(), "agent_id".to_string()),
        ("Created".to_string(), "Created".to_string()),
    ]);
    browser.set_help(
        Some(
            "**Keys:** `↑`/`↓` focus sequence ID · `Enter` open · `y` copy · `e` edit · `d` delete · `/` search"
                .to_string(),
        ),
        Some("**Keys:** `Esc` back · `y` copy · `e` edit · `d` delete · `/` search".to_string()),
    );
    browser.set_empty_message(Some(
        "No transcript entries found for the active pane.".to_string(),
    ));
}

/// One `/show-issues` read rendered for whichever lane asked for it.
pub(crate) struct RuntimeIssueBrowserRead {
    /// Browser the actor installs as the pane overlay.
    pub browser: RecordBrowser,
    /// Overlay source retained for refreshes and scope indicators.
    pub source: Option<RuntimeRecordBrowserOverlaySource>,
    /// Page markdown the response body carries.
    pub markdown: String,
    /// `--save` destination argument, when the invocation asked for a page file.
    pub save_path: Option<String>,
}

/// Builds the `/show-issues` browser from one issue-store read.
///
/// The inline handler and the deferred executor share this sequence, so the page,
/// the overlay, and the scope indicator are identical whichever lane produced
/// them. Saving is the caller's job: the inline lane writes the page file, and the
/// deferred gate keeps the `--save` form on that lane.
pub(crate) fn read_issue_browser(
    database_path: crate::storage::issues::IssueDatabasePath,
    current_project: String,
    input: &str,
) -> Result<RuntimeIssueBrowserRead> {
    let slash = parse_slash_command(input)?
        .ok_or_else(|| MezError::invalid_args("show-issues command must be a slash command"))?;
    let args = parse_show_issues_args(&slash.args)?;
    let project_glob = args
        .project_glob
        .clone()
        .or_else(|| (!args.all_projects).then_some(current_project.clone()));
    let store = crate::storage::issues::IssueStore::from_database_path(database_path);
    let issue_state = args.state;
    let source = Some(RuntimeRecordBrowserOverlaySource::Issues {
        project_glob: project_glob.clone(),
        default_project_glob: project_glob.clone(),
        kind: args.kind,
        state: issue_state,
        active_only: args.state.is_none() && args.detail_id.is_none(),
        text: args.text.clone(),
        limit: args.limit,
    });
    let records = if let Some(id) = args.detail_id.as_ref() {
        let detail_project = args.project_glob.as_deref().unwrap_or(&current_project);
        store
            .get_issue(detail_project.to_string(), id.clone())?
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        let query = mez_agent::issues::IssueBrowserQuery::new(
            project_glob.clone(),
            args.kind,
            issue_state,
            args.text.clone(),
            Some(args.limit),
        )?
        .excluding_resolved_if(source.as_ref().is_some_and(|source| {
            matches!(
                source,
                RuntimeRecordBrowserOverlaySource::Issues {
                    active_only: true,
                    ..
                }
            )
        }));
        store.query_issue_browser(&query)?.into_iter().collect()
    };
    let mut browser = RecordBrowser::new(
        if args.detail_id.is_some() {
            "Issue detail"
        } else {
            "Issues"
        },
        records.into_iter().map(issue_browser_record).collect(),
        issue_kind_filter_choices(),
    )?;
    browser.enable_deletion();
    configure_issue_record_browser(&mut browser, args.state.is_none());
    browser.set_kind_filter_value(args.kind.map(|kind| kind.as_str().to_string()))?;
    if let Some(source) = source.as_ref() {
        set_record_browser_scope_indicator(&mut browser, source);
    }
    if args.detail_id.is_some() {
        browser.show_first_record_detail();
    }
    let page = browser.render_page();
    Ok(RuntimeIssueBrowserRead {
        browser,
        source,
        markdown: page.raw_markdown,
        save_path: args.save_path,
    })
}

/// Reports whether one `/show-issues` invocation renders a browser overlay.
///
/// The `--save` form writes a page file, so it keeps running inline until the
/// deferred outcome can carry a mutation body the way the browser form carries
/// the overlay.
pub(crate) fn show_issues_args_are_browser_form(input: &str) -> bool {
    let Ok(Some(invocation)) = parse_slash_command(input) else {
        return false;
    };
    matches!(
        parse_show_issues_args(invocation.args.trim()),
        Ok(args) if args.save_path.is_none()
    )
}

/// Reads one pane's context browser for a deferred `/show-context` command.
///
/// The read is the same static one the overlay refresh lane uses, so the deferred
/// command and its refreshes cannot disagree about what the pane owns.
pub(crate) fn read_context_browser_for_command(
    store: &crate::storage::transcript::AgentTranscriptStore,
    conversation_id: &str,
    pane_id: &str,
    input: &str,
) -> Result<RuntimeContextBrowserRead> {
    let slash = parse_slash_command(input)?
        .ok_or_else(|| MezError::invalid_args("show-context command must be a slash command"))?;
    if slash.args.split_whitespace().next() == Some("activity") {
        return read_activity_browser(store, conversation_id, pane_id, &slash.args);
    }
    let args = slash.args.split_whitespace().collect::<Vec<_>>();
    let detail_sequence = match args.as_slice() {
        [] => None,
        [sequence] => Some(sequence.parse::<u64>().map_err(|_| {
            MezError::invalid_args("show-context transcript sequence must be an integer")
        })?),
        _ => {
            return Err(MezError::invalid_args(
                "show-context accepts at most one transcript sequence",
            ));
        }
    };
    let mut browser =
        RuntimeSessionService::read_context_browser_for_refresh(store, conversation_id, pane_id)?;
    if let Some(sequence) = detail_sequence {
        if !browser.set_active_record_id(&sequence.to_string()) {
            return Err(MezError::new(
                crate::error::MezErrorKind::NotFound,
                "context entry was not found in the active pane",
            ));
        }
        browser.apply_action(mez_mux::record_browser::RecordBrowserAction::OpenActive)?;
    }
    let page = browser.render_page();
    Ok(RuntimeContextBrowserRead {
        browser,
        source: Some(RuntimeRecordBrowserOverlaySource::Context {
            conversation_id: conversation_id.to_string(),
            pane_id: pane_id.to_string(),
        }),
        markdown: page.raw_markdown,
    })
}

/// Reports whether one `/show-context` invocation opens the browser form.
///
/// The deferred lane owns the pager, so only the forms it executes - no argument
/// or one transcript sequence - may move off the actor; other forms keep the
/// inline arm and its own diagnostic.
pub(crate) fn show_context_args_are_browser_form(input: &str) -> bool {
    let Ok(Some(invocation)) = parse_slash_command(input) else {
        return false;
    };
    if invocation.args.split_whitespace().next() == Some("activity") {
        let args = invocation.args.split_whitespace().collect::<Vec<_>>();
        return matches!(args.as_slice(), ["activity"])
            || matches!(args.as_slice(), ["activity", sequence] if sequence.parse::<u64>().is_ok());
    }
    let mut args = invocation.args.split_whitespace();
    match (args.next(), args.next()) {
        (None, None) => true,
        (Some(sequence), None) => sequence.parse::<u64>().is_ok(),
        _ => false,
    }
}

/// One `/show-context` read rendered for whichever lane asked for it.
pub(crate) struct RuntimeContextBrowserRead {
    /// Browser the actor installs as the pane overlay.
    pub browser: RecordBrowser,
    /// Overlay source retained for refreshes and scope indicators.
    pub source: Option<RuntimeRecordBrowserOverlaySource>,
    /// Page markdown the response body carries.
    pub markdown: String,
}

/// One `/show-memories` read rendered for whichever lane asked for it.
pub(crate) struct RuntimeMemoryBrowserRead {
    /// Browser the actor installs as the pane overlay.
    pub browser: RecordBrowser,
    /// Overlay source retained for refreshes and scope indicators.
    pub source: Option<RuntimeRecordBrowserOverlaySource>,
    /// Page markdown the response body carries.
    pub markdown: String,
    /// `--save` destination argument, when the invocation asked for a page file.
    pub save_path: Option<String>,
}

/// Builds the `/show-memories` browser from one persistent-memory read.
///
/// The inline handler and the deferred executor share this sequence, so the page,
/// the overlay, and the scope indicator are identical whichever lane produced
/// them. `pane_scope` is the pane's effective remember scope, which the caller
/// resolves while it still owns the pane. Saving is the caller's job: the inline
/// lane writes the page file, and the deferred gate keeps the `--save` form there.
pub(crate) fn read_memory_browser(
    config_root: std::path::PathBuf,
    pane_scope: mez_agent::memory::MemoryScope,
    input: &str,
) -> Result<RuntimeMemoryBrowserRead> {
    let slash = parse_slash_command(input)?
        .ok_or_else(|| MezError::invalid_args("show-memories command must be a slash command"))?;
    let args = parse_show_memories_args(&slash.args)?;
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    let scope = if args.all_scopes {
        None
    } else {
        Some(args.scope.unwrap_or(pane_scope))
    };
    let memory_state = Some(args.state.unwrap_or(mez_agent::memory::MemoryState::Active));
    let source = Some(RuntimeRecordBrowserOverlaySource::Memories {
        scope: scope.clone(),
        default_scope: scope.clone(),
        kind: args.kind,
        state: memory_state,
        text: args.text.clone(),
        limit: args.limit,
    });
    let records = if let Some(id) = args.detail_id.as_ref() {
        vec![store.inspect(id)?]
    } else {
        store
            .search(&MemorySearchRequest {
                query: args.text.clone(),
                scope: scope.clone(),
                kind: args.kind,
                state: memory_state,
                source: None,
                limit: args.limit,
            })?
            .into_iter()
            .map(|result| result.record)
            .collect()
    };
    let mut browser = RecordBrowser::new(
        if args.detail_id.is_some() {
            "Memory detail"
        } else {
            "Memories"
        },
        records.into_iter().map(memory_browser_record).collect(),
        memory_kind_filter_choices(),
    )?;
    browser.enable_deletion();
    configure_memory_record_browser(&mut browser);
    browser.set_kind_filter_value(args.kind.map(|kind| kind_name(kind).to_string()))?;
    if let Some(source) = source.as_ref() {
        set_record_browser_scope_indicator(&mut browser, source);
    }
    if args.detail_id.is_some() {
        browser.show_first_record_detail();
    }
    let page = browser.render_page();
    Ok(RuntimeMemoryBrowserRead {
        browser,
        source,
        markdown: page.raw_markdown,
        save_path: args.save_path,
    })
}

/// Reports whether one `/show-memories` invocation renders a browser overlay.
///
/// The `--save` form writes a page file, so it keeps running inline until the
/// deferred outcome can carry a mutation body the way the browser form carries
/// the overlay.
pub(crate) fn show_memories_args_are_browser_form(input: &str) -> bool {
    let Ok(Some(invocation)) = parse_slash_command(input) else {
        return false;
    };
    matches!(
        parse_show_memories_args(invocation.args.trim()),
        Ok(args) if args.save_path.is_none()
    )
}

/// Applies the table presentation shared by issue browser construction paths.
fn configure_issue_record_browser(browser: &mut RecordBrowser, closed_toggle_enabled: bool) {
    browser.enable_scope_toggle();
    if closed_toggle_enabled {
        browser.enable_closed_toggle();
    }
    browser.enable_project_filter();
    browser.enable_text_filter();
    browser.enable_primary_edit();
    browser.enable_secondary_edit();
    browser.set_table_id_column("Issue");
    browser.set_table_columns_with_labels(vec![
        ("Summary".to_string(), "summary".to_string()),
        ("Project".to_string(), "project".to_string()),
        ("Kind".to_string(), "kind".to_string()),
        ("State".to_string(), "state".to_string()),
        ("Priority".to_string(), "priority".to_string()),
        ("Updated".to_string(), "Updated".to_string()),
    ]);
    let closed_toggle_help = if closed_toggle_enabled {
        " · `r` closed/active"
    } else {
        ""
    };
    browser.set_help(
        Some(format!("**Keys:** `↑`/`↓` focus issue ID · `Enter` open · `y` copy · `e` body · `E` notes · `f` fix issue · `a` all/default scope{closed_toggle_help} · `k` kind · `p` project · `x` text · `d` delete · `s` save")),
        Some(format!("**Keys:** `Esc` back · `y` copy · `e` body · `E` notes · `f` fix issue · `a` all/default scope{closed_toggle_help} · `k` kind · `p` project · `x` text · `d` delete · `s` save")),
    );
    browser.set_empty_message(Some("No issues found.".to_string()));
}

/// Applies the table presentation shared by memory browser construction paths.
fn configure_memory_record_browser(browser: &mut RecordBrowser) {
    browser.enable_scope_toggle();
    browser.enable_project_filter();
    browser.enable_text_filter();
    browser.enable_primary_edit();
    browser.set_table_id_column("UUID");
    browser.set_table_columns_with_labels(vec![
        ("Summary".to_string(), "summary".to_string()),
        ("Scope".to_string(), "scope".to_string()),
        ("Kind".to_string(), "kind".to_string()),
        ("State".to_string(), "state".to_string()),
        ("Priority".to_string(), "priority".to_string()),
        ("Updated".to_string(), "Updated".to_string()),
    ]);
    browser.set_help(
        Some("**Keys:** `↑`/`↓` focus memory UUID · `Enter` open · `y` copy · `e` edit · `a` all/default scope · `k` kind · `p` project · `x` text · `d` delete · `s` save".to_string()),
        Some("**Keys:** `Esc` back · `y` copy · `e` edit · `a` all/default scope · `k` kind · `p` project · `x` text · `d` delete · `s` save".to_string()),
    );
    browser.set_empty_message(Some("No memories found.".to_string()));
}

/// Applies the retained backend scope as visible record-browser context.
fn set_record_browser_scope_indicator(
    browser: &mut RecordBrowser,
    source: &RuntimeRecordBrowserOverlaySource,
) {
    let indicator = match source {
        RuntimeRecordBrowserOverlaySource::Agents { .. } => "live runtime session".to_string(),
        RuntimeRecordBrowserOverlaySource::Themes { .. } => "effective theme catalog".to_string(),
        RuntimeRecordBrowserOverlaySource::TerminalWindows { group_id, .. } => {
            format!("window group {group_id}")
        }
        RuntimeRecordBrowserOverlaySource::Approvals => "live session".to_string(),
        RuntimeRecordBrowserOverlaySource::SavedSessions { directory, .. } => directory
            .clone()
            .unwrap_or_else(|| "all projects".to_string()),
        RuntimeRecordBrowserOverlaySource::Personalities { pane_id } => {
            format!("current pane {pane_id}")
        }
        RuntimeRecordBrowserOverlaySource::Context { pane_id, .. } => {
            format!("current pane {pane_id}")
        }
        RuntimeRecordBrowserOverlaySource::Issues { project_glob, .. } => project_glob
            .clone()
            .unwrap_or_else(|| "all projects".to_string()),
        RuntimeRecordBrowserOverlaySource::Memories { scope, .. } => scope
            .as_ref()
            .map(runtime_remember_scope_display)
            .unwrap_or_else(|| "all scopes".to_string()),
    };
    browser.set_scope_indicator(Some(indicator));
}

/// Returns the optional approval id for one `/show-approvals` invocation.
///
/// The inline handler and the deferred executor share this validation, so both
/// lanes reject an over-long argument list with the same inline error kind.
pub(crate) fn runtime_agent_approval_args(input: &str) -> Result<Option<String>> {
    let slash = parse_slash_command(input)?
        .ok_or_else(|| MezError::invalid_args("show-approvals command must be a slash command"))?;
    let args = slash.args.split_whitespace().collect::<Vec<_>>();
    if args.len() > 1 {
        return Err(MezError::invalid_args(
            "show-approvals accepts at most one approval id",
        ));
    }
    Ok(args.first().map(|approval_id| (*approval_id).to_string()))
}

/// Builds the pending-approval browser from an owned queue snapshot.
///
/// The snapshot keeps the build independent of actor state: the inline handler
/// borrows the live queue, the deferred executor clones the claimed copy, and an
/// unknown requested id refuses with the same not-found error in both lanes.
pub(crate) fn runtime_agent_approval_browser(
    approvals: Vec<mez_agent::permissions::BlockedApprovalRequest>,
    active_approval_id: Option<&str>,
) -> Result<RecordBrowser> {
    let mut approvals = approvals;
    approvals.sort_by(|left, right| {
        left.created_at_unix_seconds
            .cmp(&right.created_at_unix_seconds)
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut browser = RecordBrowser::new(
        "Pending approvals",
        approvals.iter().map(approval_browser_record).collect(),
        Vec::new(),
    )?;
    browser.set_table_id_column("Approval");
    browser.set_table_columns(vec![
        "Summary".to_string(),
        "Pane".to_string(),
        "Agent".to_string(),
        "Action".to_string(),
    ]);
    browser.set_help(
        Some(
            "**Keys:** `↑`/`↓` focus approval ID · `Enter` open · `y` copy · `a` approve once · `d` deny · `/` search"
                .to_string(),
        ),
        Some(
            "**Keys:** `Esc` back · `y` copy · `a` approve once · `d` deny · `/` search"
                .to_string(),
        ),
    );
    browser.set_empty_message(Some("No pending approvals.".to_string()));
    if let Some(approval_id) = active_approval_id {
        if !browser.set_active_record_id(approval_id) {
            return Err(MezError::new(
                crate::error::MezErrorKind::NotFound,
                "pending approval was not found",
            ));
        }
        browser.apply_action(mez_mux::record_browser::RecordBrowserAction::OpenActive)?;
    }
    Ok(browser)
}

/// Projects one pending approval into a single-link browser record.
fn approval_browser_record(
    approval: &mez_agent::permissions::BlockedApprovalRequest,
) -> RecordBrowserRecord {
    let metadata = vec![
        ("Pane".to_string(), approval.pane_id.clone()),
        ("Agent".to_string(), approval.requesting_agent_id.clone()),
        ("Action".to_string(), approval.action_kind.clone()),
        ("Summary".to_string(), approval.action_summary.clone()),
        (
            "Created".to_string(),
            approval
                .created_at_unix_seconds
                .map(record_timestamp_display)
                .unwrap_or_else(|| "unknown".to_string()),
        ),
    ];
    let mut markdown = vec![format!("**Summary:** {}", approval.action_summary)];
    if !approval.declared_effects.is_empty() {
        markdown.push(format!(
            "**Declared effects:** {}",
            approval.declared_effects.join(", ")
        ));
    }
    if !approval.matched_rules.is_empty() {
        markdown.push(format!(
            "**Matched rules:** {}",
            approval.matched_rules.join(", ")
        ));
    }
    if !approval.parent_agent_chain.is_empty() {
        markdown.push(format!(
            "**Parent agent chain:** {}",
            approval.parent_agent_chain.join(" → ")
        ));
    }
    RecordBrowserRecord {
        id: approval.id.clone(),
        open_command: Some(format!("/show-approvals {}", approval.id)),
        title: format!("{} — {}", approval.action_kind, approval.action_summary),
        metadata,
        markdown: markdown.join("\n\n"),
    }
}

#[derive(Debug, Default)]
struct ShowIssuesArgs {
    project_glob: Option<String>,
    all_projects: bool,
    kind: Option<mez_agent::issues::IssueKind>,
    state: Option<mez_agent::issues::IssueState>,
    text: Option<String>,
    limit: usize,
    save_path: Option<String>,
    detail_id: Option<String>,
}

#[derive(Debug, Default)]
struct ShowMemoriesArgs {
    all_scopes: bool,
    scope: Option<mez_agent::memory::MemoryScope>,
    kind: Option<mez_agent::memory::MemoryKind>,
    state: Option<mez_agent::memory::MemoryState>,
    text: Option<String>,
    limit: usize,
    save_path: Option<String>,
    detail_id: Option<String>,
}

fn parse_show_issues_args(args: &str) -> Result<ShowIssuesArgs> {
    let mut parsed = ShowIssuesArgs {
        limit: DEFAULT_SHOW_RECORD_LIMIT,
        ..ShowIssuesArgs::default()
    };
    let Some(tokens) = shlex::split(args) else {
        return Err(MezError::invalid_args(
            "show-issues arguments contain an unterminated quote",
        ));
    };
    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index].as_str() {
            "--project" | "--project-glob" => {
                index = index.saturating_add(1);
                parsed.project_glob =
                    Some(required_show_value(&tokens, index, "project")?.to_string());
            }
            "--all-projects" => parsed.all_projects = true,
            "--kind" => {
                index = index.saturating_add(1);
                parsed.kind = Some(mez_agent::issues::IssueKind::parse(required_show_value(
                    &tokens, index, "kind",
                )?)?);
            }
            "--state" => {
                index = index.saturating_add(1);
                let value = required_show_value(&tokens, index, "state")?;
                parsed.state = if value == "all" {
                    None
                } else {
                    Some(mez_agent::issues::IssueState::parse(value)?)
                };
            }
            "--text" | "--query" => {
                index = index.saturating_add(1);
                parsed.text = Some(required_show_value(&tokens, index, "text")?.to_string());
            }
            "--limit" => {
                index = index.saturating_add(1);
                parsed.limit = parse_show_limit(required_show_value(&tokens, index, "limit")?)?;
            }
            "--save" => {
                index = index.saturating_add(1);
                parsed.save_path = Some(required_show_value(&tokens, index, "save")?.to_string());
            }
            token if token.starts_with('-') => {
                return Err(MezError::invalid_args(
                    "show-issues accepts --project, --all-projects, --kind, --state, --text, --limit, --save, and an optional issue id",
                ));
            }
            id => {
                if parsed.detail_id.replace(id.to_string()).is_some() {
                    return Err(MezError::invalid_args(
                        "show-issues accepts at most one issue id",
                    ));
                }
            }
        }
        index = index.saturating_add(1);
    }
    Ok(parsed)
}

fn parse_show_memories_args(args: &str) -> Result<ShowMemoriesArgs> {
    let mut parsed = ShowMemoriesArgs {
        limit: DEFAULT_SHOW_RECORD_LIMIT,
        ..ShowMemoriesArgs::default()
    };
    let Some(tokens) = shlex::split(args) else {
        return Err(MezError::invalid_args(
            "show-memories arguments contain an unterminated quote",
        ));
    };
    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index].as_str() {
            "--scope" => {
                index = index.saturating_add(1);
                let value = required_show_value(&tokens, index, "scope")?;
                match value {
                    "all" => parsed.all_scopes = true,
                    "global" => parsed.scope = Some(mez_agent::memory::MemoryScope::Global),
                    "project" => parsed.scope = None,
                    _ => {
                        return Err(MezError::invalid_args(
                            "show-memories --scope accepts project, global, or all",
                        ));
                    }
                }
            }
            "--all-scopes" => parsed.all_scopes = true,
            "--kind" => {
                index = index.saturating_add(1);
                parsed.kind = Some(
                    parse_kind(required_show_value(&tokens, index, "kind")?)
                        .map_err(MezError::from)?,
                );
            }
            "--state" => {
                index = index.saturating_add(1);
                let value = required_show_value(&tokens, index, "state")?;
                parsed.state = if value == "all" {
                    None
                } else {
                    Some(parse_state(value).map_err(MezError::from)?)
                };
            }
            "--text" | "--query" => {
                index = index.saturating_add(1);
                parsed.text = Some(required_show_value(&tokens, index, "text")?.to_string());
            }
            "--limit" => {
                index = index.saturating_add(1);
                parsed.limit = parse_show_limit(required_show_value(&tokens, index, "limit")?)?;
            }
            "--save" => {
                index = index.saturating_add(1);
                parsed.save_path = Some(required_show_value(&tokens, index, "save")?.to_string());
            }
            token if token.starts_with('-') => {
                return Err(MezError::invalid_args(
                    "show-memories accepts --scope, --all-scopes, --kind, --state, --text, --limit, --save, and an optional memory id",
                ));
            }
            id => {
                if parsed.detail_id.replace(id.to_string()).is_some() {
                    return Err(MezError::invalid_args(
                        "show-memories accepts at most one memory id",
                    ));
                }
            }
        }
        index = index.saturating_add(1);
    }
    Ok(parsed)
}

fn required_show_value<'a>(tokens: &'a [String], index: usize, name: &str) -> Result<&'a str> {
    let value = tokens
        .get(index)
        .map(String::as_str)
        .ok_or_else(|| MezError::invalid_args(format!("show option --{name} requires a value")))?;
    if value.starts_with("--") {
        return Err(MezError::invalid_args(format!(
            "show option --{name} requires a value"
        )));
    }
    Ok(value)
}

fn parse_show_limit(value: &str) -> Result<usize> {
    let limit = value
        .parse::<usize>()
        .map_err(|_| MezError::invalid_args("show command --limit must be an integer"))?;
    if limit == 0 {
        return Err(MezError::invalid_args(
            "show command --limit must be positive",
        ));
    }
    Ok(limit.min(DEFAULT_SHOW_RECORD_LIMIT))
}

/// Formats display-only dates as RFC3339 UTC within the four-digit year range.
/// Values beyond that range remain explicitly unavailable rather than fabricated.
fn record_timestamp_display(seconds: u64) -> String {
    if seconds > 253_402_300_799 {
        return "unavailable (outside RFC3339 range)".to_string();
    }
    crate::control::unix_seconds_to_rfc3339(seconds)
}

fn context_browser_record(entry: mez_agent::transcript::TranscriptEntry) -> RecordBrowserRecord {
    let role = match entry.role {
        mez_agent::transcript::TranscriptRole::User => "user",
        mez_agent::transcript::TranscriptRole::Assistant => "assistant",
        mez_agent::transcript::TranscriptRole::Tool => "tool",
        mez_agent::transcript::TranscriptRole::System => "system",
    };
    let preview = entry
        .content
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(80).collect::<String>())
        .unwrap_or_else(|| "empty entry".to_string());
    RecordBrowserRecord {
        id: entry.sequence.to_string(),
        open_command: Some(format!("/show-context {}", entry.sequence)),
        title: format!("{role} · {preview}"),
        metadata: vec![
            ("summary".to_string(), preview),
            ("sequence".to_string(), entry.sequence.to_string()),
            ("role".to_string(), role.to_string()),
            ("turn_id".to_string(), entry.turn_id),
            ("agent_id".to_string(), entry.agent_id),
            ("pane_id".to_string(), entry.pane_id),
            (
                "Created".to_string(),
                record_timestamp_display(entry.created_at_unix_seconds),
            ),
        ],
        markdown: entry.content,
    }
}

fn issue_browser_record(record: mez_agent::issues::IssueRecord) -> RecordBrowserRecord {
    let markdown = issue_record_markdown(&record);
    RecordBrowserRecord {
        id: record.id.clone(),
        open_command: Some(format!("/show-issues {}", record.id)),
        title: record.title.clone(),
        metadata: vec![
            ("summary".to_string(), record.title),
            ("id".to_string(), record.id),
            ("project".to_string(), record.project),
            ("kind".to_string(), record.kind.as_str().to_string()),
            ("state".to_string(), record.state.as_str().to_string()),
            ("priority".to_string(), record.priority.to_string()),
            (
                "depends_on".to_string(),
                serde_json::json!(record.depends_on).to_string(),
            ),
            (
                "Created".to_string(),
                record_timestamp_display(record.created_at_unix_seconds),
            ),
            (
                "Updated".to_string(),
                record_timestamp_display(record.updated_at_unix_seconds),
            ),
        ],
        markdown,
    }
}

fn issue_record_markdown(record: &mez_agent::issues::IssueRecord) -> String {
    let mut lines = Vec::new();
    if let Some(body) = record.body.as_deref() {
        lines.push(body.to_string());
    } else {
        lines.push("_No issue body._".to_string());
    }
    if let Some(notes) = record.notes.as_deref() {
        lines.push(String::new());
        lines.push("## Notes".to_string());
        lines.push(notes.to_string());
    }
    lines.join("\n")
}

fn memory_browser_record(record: mez_agent::memory::MemoryRecord) -> RecordBrowserRecord {
    let summary = memory_record_title(&record);
    RecordBrowserRecord {
        id: record.id.clone(),
        open_command: Some(format!("/show-memories {}", record.id)),
        title: summary.clone(),
        metadata: vec![
            ("summary".to_string(), summary),
            ("uuid".to_string(), record.id),
            (
                "scope".to_string(),
                runtime_remember_scope_display(&record.scope),
            ),
            ("kind".to_string(), kind_name(record.kind).to_string()),
            ("state".to_string(), state_name(record.state).to_string()),
            ("source".to_string(), source_name(record.source).to_string()),
            ("priority".to_string(), record.priority.to_string()),
            (
                "Created".to_string(),
                record_timestamp_display(record.created_at_unix_seconds),
            ),
            (
                "Updated".to_string(),
                record_timestamp_display(record.updated_at_unix_seconds),
            ),
        ],
        markdown: record.content,
    }
}

fn memory_record_title(record: &mez_agent::memory::MemoryRecord) -> String {
    record
        .content
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(80).collect())
        .unwrap_or_else(|| record.id.clone())
}

fn issue_kind_filter_choices() -> Vec<RecordBrowserFilterChoice> {
    vec![
        RecordBrowserFilterChoice {
            label: "all kinds".to_string(),
            value: String::new(),
        },
        RecordBrowserFilterChoice {
            label: mez_agent::issues::IssueKind::Defect.as_str().to_string(),
            value: mez_agent::issues::IssueKind::Defect.as_str().to_string(),
        },
        RecordBrowserFilterChoice {
            label: mez_agent::issues::IssueKind::Task.as_str().to_string(),
            value: mez_agent::issues::IssueKind::Task.as_str().to_string(),
        },
    ]
}

fn memory_kind_filter_choices() -> Vec<RecordBrowserFilterChoice> {
    vec![
        RecordBrowserFilterChoice {
            label: "all kinds".to_string(),
            value: String::new(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Preference).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Preference).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Fact).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Fact).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Procedure).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Procedure).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Documentation).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Documentation).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Research).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Research).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Episode).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Episode).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Warning).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Warning).to_string(),
        },
        RecordBrowserFilterChoice {
            label: kind_name(mez_agent::memory::MemoryKind::Scratch).to_string(),
            value: kind_name(mez_agent::memory::MemoryKind::Scratch).to_string(),
        },
    ]
}

fn record_browser_save_destination(
    service: &RuntimeSessionService,
    pane_id: &str,
    input: &str,
) -> PathBuf {
    let path = PathBuf::from(input);
    if path.is_absolute() {
        return path;
    }
    service
        .agent_effective_working_directory(pane_id)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        .join(path)
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_SHOW_RECORD_LIMIT, parse_show_issues_args, parse_show_memories_args};

    /// Verifies `/show-issues` accepts the browser filters and save path used
    /// by the interactive issue browser command surface.
    #[test]
    fn show_issues_parser_accepts_filters_detail_and_save_path() {
        let parsed = parse_show_issues_args(
            "--project /repo/* --kind task --state in-progress --text panic --limit 20 --save out.md issue-1",
        )
        .unwrap();

        assert_eq!(parsed.project_glob.as_deref(), Some("/repo/*"));
        assert_eq!(parsed.kind, Some(mez_agent::issues::IssueKind::Task));
        assert_eq!(
            parsed.state,
            Some(mez_agent::issues::IssueState::InProgress)
        );
        assert_eq!(parsed.text.as_deref(), Some("panic"));
        assert_eq!(parsed.limit, 20);
        assert_eq!(parsed.save_path.as_deref(), Some("out.md"));
        assert_eq!(parsed.detail_id.as_deref(), Some("issue-1"));
    }

    /// Verifies `/show-memories` defaults remain bounded and parse the shared
    /// memory filters used by the record-browser adapter.
    #[test]
    fn show_memories_parser_accepts_scope_kind_state_text_and_limit() {
        let parsed = parse_show_memories_args(
            "--scope all --kind documentation --state stale --text maap --limit 250 memory-1",
        )
        .unwrap();

        assert!(parsed.all_scopes);
        assert_eq!(
            parsed.kind,
            Some(mez_agent::memory::MemoryKind::Documentation)
        );
        assert_eq!(parsed.state, Some(mez_agent::memory::MemoryState::Stale));
        assert_eq!(parsed.text.as_deref(), Some("maap"));
        assert_eq!(parsed.limit, DEFAULT_SHOW_RECORD_LIMIT);
        assert_eq!(parsed.detail_id.as_deref(), Some("memory-1"));
    }
}
