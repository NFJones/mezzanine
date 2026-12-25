//! SQLite persistence for local project issues.
//!
//! The store initializes its own schema, validates records before writes, and
//! keeps queries bounded. It deliberately uses exact project-key matching so
//! issue records from different repositories do not bleed across surfaces.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};
use sha2::{Digest, Sha256};

#[cfg(test)]
use mez_agent::issues::DEFAULT_ISSUE_PRIORITY;

#[cfg(test)]
use super::Path;
use super::{
    CompareAndSwapIssueTextResult, DeleteIssueResult, IssueBrowserQuery, IssueDatabasePath,
    IssueKind, IssueQuery, IssueRecord, IssueState, IssueTextField, IssueUpdate, MezError,
    NewIssueRecord, PathBuf, Result, UpdateIssueResult, ensure_private_parent, generate_issue_id,
    set_private_issue_file_permissions,
};

/// Rejection of an issue add or update before its write transaction commits.
#[derive(Debug)]
pub(crate) enum IssueWriteError {
    /// The final dependency graph contains unresolved direct or transitive prerequisites.
    UnresolvedPrerequisites {
        issue_id: String,
        blocking_issue_ids: Vec<String>,
    },
    /// An existing validation or infrastructure failure without blocker evidence.
    Other(MezError),
}

impl IssueWriteError {
    /// Preserves the ordinary human-facing error and moves out any typed blocker evidence.
    pub(crate) fn into_error_and_blockers(self) -> (MezError, Option<Vec<String>>) {
        match self {
            Self::UnresolvedPrerequisites {
                issue_id,
                blocking_issue_ids,
            } => {
                let error = MezError::invalid_args(format!(
                    "issue `{issue_id}` cannot be resolved while prerequisites are unresolved: {}",
                    blocking_issue_ids.join(", ")
                ));
                (error, Some(blocking_issue_ids))
            }
            Self::Other(error) => (error, None),
        }
    }
}

impl From<IssueWriteError> for MezError {
    fn from(error: IssueWriteError) -> Self {
        error.into_error_and_blockers().0
    }
}

impl From<MezError> for IssueWriteError {
    fn from(error: MezError) -> Self {
        Self::Other(error)
    }
}

impl From<rusqlite::Error> for IssueWriteError {
    fn from(error: rusqlite::Error) -> Self {
        MezError::from(error).into()
    }
}

/// SQLite-backed local issue store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueStore {
    path: PathBuf,
    manage_private_parent: bool,
}

impl IssueStore {
    /// Returns an issue store using the default database under a config root.
    #[cfg(test)]
    pub fn under_config_root(config_root: impl Into<PathBuf>) -> Self {
        Self {
            path: super::default_issue_database_path(config_root.into()),
            manage_private_parent: true,
        }
    }

    /// Builds an issue store at an explicit SQLite database path.
    #[cfg(test)]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            manage_private_parent: true,
        }
    }

    /// Builds an issue store from a resolved database location.
    pub fn from_database_path(database_path: IssueDatabasePath) -> Self {
        Self {
            manage_private_parent: database_path.manages_private_parent(),
            path: database_path.into_path(),
        }
    }

    /// Returns the SQLite database path used by this store.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Adds one issue record and returns the persisted value.
    #[cfg(test)]
    pub fn add_issue(
        &self,
        project: String,
        kind: IssueKind,
        title: String,
        body: Option<String>,
        notes: Option<String>,
        now_unix_seconds: u64,
    ) -> Result<IssueRecord> {
        self.add_issue_with_dependencies(
            NewIssueRecord {
                project,
                kind,
                state: None,
                priority: DEFAULT_ISSUE_PRIORITY,
                title,
                body,
                notes,
                depends_on: Vec::new(),
            },
            now_unix_seconds,
        )
        .map_err(MezError::from)
    }

    /// Adds one issue record with dependency ids and returns the persisted value.
    pub(crate) fn add_issue_with_dependencies(
        &self,
        fields: NewIssueRecord,
        now_unix_seconds: u64,
    ) -> std::result::Result<IssueRecord, IssueWriteError> {
        let record = IssueRecord::new_with_fields(generate_issue_id(), fields, now_unix_seconds)
            .map_err(MezError::from)?;
        let mut connection = self.open()?;
        let transaction = connection.transaction()?;
        insert_issue(&transaction, &record)?;
        validate_issue_dependency_targets(&transaction, &record.project, &record.depends_on)?;
        replace_issue_dependencies(
            &transaction,
            &record.project,
            &record.id,
            &record.depends_on,
        )?;
        ensure_no_issue_dependency_cycle(&transaction, &record.project, &record.id)?;
        if record.state == IssueState::Resolved {
            ensure_issue_prerequisites_resolved(&transaction, &record.project, &record.id)?;
        }
        transaction.commit()?;
        Ok(record)
    }

    /// Queries issues matching the provided filters.
    pub fn query_issues(&self, query: &IssueQuery) -> Result<Vec<IssueRecord>> {
        let connection = self.open()?;
        let mut sql = String::from(
            "SELECT id, project, kind, state, priority, title, body, notes, created_at, updated_at FROM issues WHERE project = ?1",
        );
        let kind_name = query.kind.map(IssueKind::as_str);
        let state_name = query.state.map(IssueState::as_str);
        let mut parameter_index = 2usize;
        if kind_name.is_some() {
            sql.push_str(&format!(" AND kind = ?{parameter_index}"));
            parameter_index = parameter_index.saturating_add(1);
        }
        if state_name.is_some() {
            sql.push_str(&format!(" AND state = ?{parameter_index}"));
            parameter_index = parameter_index.saturating_add(1);
        }
        let text = query
            .text
            .as_deref()
            .map(|value| format!("%{}%", escape_like(value)));
        if text.is_some() {
            sql.push_str(&format!(
                " AND (id LIKE ?{parameter_index} ESCAPE '\\' OR title LIKE ?{parameter_index} ESCAPE '\\' OR body LIKE ?{parameter_index} ESCAPE '\\')"
            ));
            parameter_index = parameter_index.saturating_add(1);
        }
        sql.push_str(" ORDER BY updated_at DESC, created_at DESC, id ASC LIMIT ?");
        sql.push_str(&parameter_index.to_string());

        let limit = i64::try_from(query.limit)
            .map_err(|_| MezError::invalid_args("issue query limit exceeded SQLite range"))?;
        let mut statement = connection.prepare(&sql)?;
        let rows = match (kind_name, state_name, text) {
            (Some(kind), Some(state), Some(text)) => statement.query_map(
                params![query.project, kind, state, text, limit],
                row_to_issue_record,
            )?,
            (Some(kind), Some(state), None) => statement.query_map(
                params![query.project, kind, state, limit],
                row_to_issue_record,
            )?,
            (Some(kind), None, Some(text)) => statement.query_map(
                params![query.project, kind, text, limit],
                row_to_issue_record,
            )?,
            (Some(kind), None, None) => {
                statement.query_map(params![query.project, kind, limit], row_to_issue_record)?
            }
            (None, Some(state), Some(text)) => statement.query_map(
                params![query.project, state, text, limit],
                row_to_issue_record,
            )?,
            (None, Some(state), None) => {
                statement.query_map(params![query.project, state, limit], row_to_issue_record)?
            }
            (None, None, Some(text)) => {
                statement.query_map(params![query.project, text, limit], row_to_issue_record)?
            }
            (None, None, None) => {
                statement.query_map(params![query.project, limit], row_to_issue_record)?
            }
        };
        let mut records = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(MezError::from)?;
        load_issue_dependencies(&connection, &query.project, &mut records)?;
        Ok(records)
    }

    /// Queries issues for the interactive issue browser.
    pub fn query_issue_browser(&self, query: &IssueBrowserQuery) -> Result<Vec<IssueRecord>> {
        let connection = self.open()?;
        let mut sql = String::from(
            "SELECT id, project, kind, state, priority, title, NULL, NULL, created_at, updated_at FROM issues WHERE 1 = 1",
        );
        let project_glob = query.project_glob.as_deref().map(project_glob_like_pattern);
        let kind_name = query.kind.map(IssueKind::as_str);
        let state_name = query.state.map(IssueState::as_str);
        let text = query
            .text
            .as_deref()
            .map(|value| format!("%{}%", escape_like(value)));
        let mut parameter_index = 1usize;
        if project_glob.is_some() {
            sql.push_str(&format!(" AND project LIKE ?{parameter_index} ESCAPE '\\'"));
            parameter_index = parameter_index.saturating_add(1);
        }
        if kind_name.is_some() {
            sql.push_str(&format!(" AND kind = ?{parameter_index}"));
            parameter_index = parameter_index.saturating_add(1);
        }
        if state_name.is_some() {
            sql.push_str(&format!(" AND state = ?{parameter_index}"));
            parameter_index = parameter_index.saturating_add(1);
        }
        if query.exclude_resolved {
            sql.push_str(" AND state <> 'resolved'");
        }
        if text.is_some() {
            sql.push_str(&format!(
                " AND (title LIKE ?{parameter_index} ESCAPE '\\' OR body LIKE ?{parameter_index} ESCAPE '\\')"
            ));
            parameter_index = parameter_index.saturating_add(1);
        }
        sql.push_str(" ORDER BY updated_at DESC, created_at DESC, id ASC LIMIT ?");
        sql.push_str(&parameter_index.to_string());

        let limit = i64::try_from(query.limit).map_err(|_| {
            MezError::invalid_args("issue browser query limit exceeded SQLite range")
        })?;
        let mut statement = connection.prepare(&sql)?;
        let rows = match (project_glob, kind_name, state_name, text) {
            (Some(project), Some(kind), Some(state), Some(text)) => statement.query_map(
                params![project, kind, state, text, limit],
                row_to_issue_record,
            )?,
            (Some(project), Some(kind), Some(state), None) => {
                statement.query_map(params![project, kind, state, limit], row_to_issue_record)?
            }
            (Some(project), Some(kind), None, Some(text)) => {
                statement.query_map(params![project, kind, text, limit], row_to_issue_record)?
            }
            (Some(project), Some(kind), None, None) => {
                statement.query_map(params![project, kind, limit], row_to_issue_record)?
            }
            (Some(project), None, Some(state), Some(text)) => {
                statement.query_map(params![project, state, text, limit], row_to_issue_record)?
            }
            (Some(project), None, Some(state), None) => {
                statement.query_map(params![project, state, limit], row_to_issue_record)?
            }
            (Some(project), None, None, Some(text)) => {
                statement.query_map(params![project, text, limit], row_to_issue_record)?
            }
            (Some(project), None, None, None) => {
                statement.query_map(params![project, limit], row_to_issue_record)?
            }
            (None, Some(kind), Some(state), Some(text)) => {
                statement.query_map(params![kind, state, text, limit], row_to_issue_record)?
            }
            (None, Some(kind), Some(state), None) => {
                statement.query_map(params![kind, state, limit], row_to_issue_record)?
            }
            (None, Some(kind), None, Some(text)) => {
                statement.query_map(params![kind, text, limit], row_to_issue_record)?
            }
            (None, Some(kind), None, None) => {
                statement.query_map(params![kind, limit], row_to_issue_record)?
            }
            (None, None, Some(state), Some(text)) => {
                statement.query_map(params![state, text, limit], row_to_issue_record)?
            }
            (None, None, Some(state), None) => {
                statement.query_map(params![state, limit], row_to_issue_record)?
            }
            (None, None, None, Some(text)) => {
                statement.query_map(params![text, limit], row_to_issue_record)?
            }
            (None, None, None, None) => statement.query_map(params![limit], row_to_issue_record)?,
        };
        let mut records = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(MezError::from)?;
        load_issue_browser_dependencies(&connection, &mut records)?;
        Ok(records)
    }

    /// Lists distinct nonempty issue project keys in deterministic lexical order.
    pub fn list_issue_projects(&self) -> Result<Vec<String>> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT DISTINCT project FROM issues WHERE TRIM(project) <> '' ORDER BY project ASC",
        )?;
        statement
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(MezError::from)
    }

    /// Deletes one issue by project and id.
    pub fn delete_issue(&self, project: String, id: String) -> Result<DeleteIssueResult> {
        super::validate_project_key(&project)?;
        if id.trim().is_empty() {
            return Err(MezError::invalid_args("issue id must not be empty"));
        }
        let mut connection = self.open()?;
        let transaction = connection.transaction()?;
        let mut statement = transaction.prepare(
            "SELECT issues.id FROM issue_dependencies
             JOIN issues ON issues.project = issue_dependencies.project
                AND issues.id = issue_dependencies.issue_id
             WHERE issue_dependencies.project = ?1
               AND issue_dependencies.depends_on_id = ?2
               AND issues.state <> 'resolved'
             ORDER BY issues.id ASC",
        )?;
        let open_dependents = statement
            .query_map(params![project, id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        if !open_dependents.is_empty() {
            return Err(MezError::conflict(format!(
                "issue cannot be deleted while open issues depend on it: {}",
                open_dependents.join(", ")
            )));
        }
        let changed = transaction.execute(
            "DELETE FROM issues WHERE project = ?1 AND id = ?2",
            params![project, id],
        )?;
        transaction.commit()?;
        Ok(DeleteIssueResult {
            project,
            id,
            deleted: changed > 0,
        })
    }

    /// Returns one issue by project and id when it exists.
    pub fn get_issue(&self, project: String, id: String) -> Result<Option<IssueRecord>> {
        super::validate_project_key(&project)?;
        if id.trim().is_empty() {
            return Err(MezError::invalid_args("issue id must not be empty"));
        }
        let connection = self.open()?;
        select_issue(&connection, &project, &id)
    }

    /// Returns a canonical SHA-256 revision covering every persisted issue field.
    pub fn issue_revision(&self, record: &IssueRecord) -> Result<String> {
        record.validate()?;
        Ok(issue_record_revision(record))
    }

    /// Updates one free-form issue field only when the full record is unchanged.
    pub fn compare_and_swap_issue_text(
        &self,
        project: &str,
        id: &str,
        field: IssueTextField,
        expected_revision: &str,
        content: Option<String>,
        now_unix_seconds: u64,
    ) -> Result<CompareAndSwapIssueTextResult> {
        super::validate_project_key(project)?;
        if id.trim().is_empty() {
            return Err(MezError::invalid_args("issue id must not be empty"));
        }
        validate_revision_token(expected_revision, "issue revision")?;
        let mut connection = self.open()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut record) = select_issue(&transaction, project, id)? else {
            transaction.commit()?;
            return Ok(CompareAndSwapIssueTextResult::Deleted);
        };
        let current_revision = issue_record_revision(&record);
        if current_revision != expected_revision {
            transaction.commit()?;
            return Ok(CompareAndSwapIssueTextResult::Stale { current_revision });
        }
        match field {
            IssueTextField::Body => record.body = content,
            IssueTextField::Notes => record.notes = content,
        }
        record.updated_at_unix_seconds = now_unix_seconds;
        record.validate()?;
        update_issue_row(&transaction, &record)?;
        transaction.commit()?;
        Ok(CompareAndSwapIssueTextResult::Updated(record))
    }

    /// Updates one issue by project and id and returns the updated record.
    pub(crate) fn update_issue(
        &self,
        project: String,
        id: String,
        update: IssueUpdate,
        now_unix_seconds: u64,
    ) -> std::result::Result<UpdateIssueResult, IssueWriteError> {
        super::validate_project_key(&project).map_err(MezError::from)?;
        if id.trim().is_empty() {
            return Err(MezError::invalid_args("issue id must not be empty").into());
        }
        update.validate().map_err(MezError::from)?;
        let mut connection = self.open()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut record) = select_issue(&transaction, &project, &id)? else {
            return Ok(UpdateIssueResult {
                project,
                id,
                updated: false,
                record: None,
            });
        };
        if let Some(kind) = update.kind {
            record.kind = kind;
        }
        if let Some(state) = update.state {
            record.state = state;
        }
        if let Some(priority) = update.priority {
            record.priority = priority;
        }
        if let Some(title) = update.title {
            record.title = title;
        }
        if update.clear_body {
            record.body = None;
        } else if let Some(body) = update.body {
            record.body = Some(body);
        }
        if update.clear_notes {
            record.notes = None;
        } else if let Some(notes) = update.notes {
            record.notes = Some(notes);
        }
        let check_resolution = update.state == Some(IssueState::Resolved)
            || update.clear_depends_on
            || update.depends_on.is_some();
        if update.clear_depends_on {
            record.depends_on = Vec::new();
        } else if let Some(depends_on) = update.depends_on {
            record.depends_on = depends_on;
        }
        record.updated_at_unix_seconds = now_unix_seconds;
        record.validate().map_err(MezError::from)?;
        validate_issue_dependency_targets(&transaction, &project, &record.depends_on)?;
        update_issue_row(&transaction, &record)?;
        replace_issue_dependencies(&transaction, &project, &id, &record.depends_on)?;
        ensure_no_issue_dependency_cycle(&transaction, &project, &id)?;
        if check_resolution && record.state == IssueState::Resolved {
            ensure_issue_prerequisites_resolved(&transaction, &project, &id)?;
        }
        transaction.commit()?;
        Ok(UpdateIssueResult {
            project,
            id,
            updated: true,
            record: Some(record),
        })
    }

    fn open(&self) -> Result<Connection> {
        if self.manage_private_parent {
            ensure_private_parent(&self.path)?;
        }
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(ISSUE_STORE_BUSY_TIMEOUT)?;
        initialize_schema(&connection)?;
        set_private_issue_file_permissions(&self.path)?;
        Ok(connection)
    }
}

/// Busy timeout for one issue-store connection.
///
/// Deferred `/issue` reads open their own connection on a worker while inline
/// mutations still write on the actor, so the first creation, a legacy rebuild, or
/// a non-WAL conversion can contend. Without a timeout rusqlite fails the loser
/// immediately with `SQLITE_BUSY`; this budget matches the other small stores.
const ISSUE_STORE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

fn initialize_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS issues (
             id TEXT PRIMARY KEY NOT NULL,
             project TEXT NOT NULL,
             kind TEXT NOT NULL CHECK (kind IN ('defect', 'task')),
             state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'in-progress', 'resolved')),
             priority INTEGER NOT NULL DEFAULT 10 CHECK (priority >= 0 AND priority <= 100),
             title TEXT NOT NULL,
             body TEXT,
             notes TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS issue_dependencies (
             project TEXT NOT NULL,
             issue_id TEXT NOT NULL,
             depends_on_id TEXT NOT NULL,
             PRIMARY KEY (project, issue_id, depends_on_id),
             FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE,
             FOREIGN KEY (depends_on_id) REFERENCES issues(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS issue_dependencies_project_issue_idx
             ON issue_dependencies(project, issue_id);
         CREATE INDEX IF NOT EXISTS issue_dependencies_project_depends_on_idx
             ON issue_dependencies(project, depends_on_id);",
    )?;
    ensure_notes_column(connection)?;
    ensure_priority_column(connection)?;
    ensure_state_column(connection)?;
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS issues_project_kind_idx
             ON issues(project, kind, updated_at DESC, id ASC);
         CREATE INDEX IF NOT EXISTS issues_project_updated_idx
             ON issues(project, updated_at DESC, id ASC);
         CREATE INDEX IF NOT EXISTS issues_project_state_kind_idx
             ON issues(project, state, kind, updated_at DESC, id ASC);",
    )?;
    Ok(())
}

fn ensure_state_column(connection: &Connection) -> Result<()> {
    let has_state = {
        let mut statement = connection.prepare("PRAGMA table_info(issues)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        let mut has_state = false;
        for column in columns {
            has_state |= column? == "state";
        }
        has_state
    };
    if has_state {
        return ensure_in_progress_state_constraint(connection);
    }
    connection.execute(
        "ALTER TABLE issues ADD COLUMN state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'in-progress', 'resolved'))",
        [],
    )?;
    Ok(())
}

/// Rebuilds legacy issue tables whose state constraint predates in-progress.
fn ensure_in_progress_state_constraint(connection: &Connection) -> Result<()> {
    let schema: String = connection.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'issues'",
        [],
        |row| row.get(0),
    )?;
    if schema.contains("'in-progress'") {
        return Ok(());
    }
    connection.execute_batch(
        "PRAGMA foreign_keys = OFF;
         BEGIN IMMEDIATE;
         CREATE TABLE issues_with_in_progress (
             id TEXT PRIMARY KEY NOT NULL,
             project TEXT NOT NULL,
             kind TEXT NOT NULL CHECK (kind IN ('defect', 'task')),
             state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'in-progress', 'resolved')),
             priority INTEGER NOT NULL DEFAULT 10 CHECK (priority >= 0 AND priority <= 100),
             title TEXT NOT NULL,
             body TEXT,
             notes TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         INSERT INTO issues_with_in_progress
             (id, project, kind, state, priority, title, body, notes, created_at, updated_at)
             SELECT id, project, kind, state, priority, title, body, notes, created_at, updated_at
             FROM issues;
         DROP TABLE issues;
         ALTER TABLE issues_with_in_progress RENAME TO issues;
         COMMIT;
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

fn ensure_notes_column(connection: &Connection) -> Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(issues)")?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for column in columns {
        if column? == "notes" {
            return Ok(());
        }
    }
    connection.execute("ALTER TABLE issues ADD COLUMN notes TEXT", [])?;
    Ok(())
}

/// Adds bounded priority storage to issue databases created by older releases.
fn ensure_priority_column(connection: &Connection) -> Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(issues)")?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for column in columns {
        if column? == "priority" {
            return Ok(());
        }
    }
    connection.execute(
        "ALTER TABLE issues ADD COLUMN priority INTEGER NOT NULL DEFAULT 10 CHECK (priority >= 0 AND priority <= 100)",
        [],
    )?;
    Ok(())
}

fn insert_issue(connection: &Connection, record: &IssueRecord) -> Result<()> {
    record.validate()?;
    connection.execute(
        "INSERT INTO issues (id, project, kind, state, priority, title, body, notes, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            record.id,
            record.project,
            record.kind.as_str(),
            record.state.as_str(),
            record.priority,
            record.title,
            record.body,
            record.notes,
            sqlite_i64_from_u64(record.created_at_unix_seconds)?,
            sqlite_i64_from_u64(record.updated_at_unix_seconds)?,
        ],
    )?;
    Ok(())
}

fn row_to_issue_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<IssueRecord> {
    let kind: String = row.get(2)?;
    let state: String = row.get(3)?;
    Ok(IssueRecord {
        id: row.get(0)?,
        project: row.get(1)?,
        kind: IssueKind::parse(&kind).map_err(|error| rusqlite_from_mez_error(error.into()))?,
        state: IssueState::parse(&state).map_err(|error| rusqlite_from_mez_error(error.into()))?,
        priority: row.get(4)?,
        title: row.get(5)?,
        body: row.get(6)?,
        notes: row.get(7)?,
        depends_on: Vec::new(),
        created_at_unix_seconds: row_u64(row, 8)?,
        updated_at_unix_seconds: row_u64(row, 9)?,
    })
}

fn update_issue_row(connection: &Connection, record: &IssueRecord) -> Result<()> {
    connection.execute(
        "UPDATE issues SET kind = ?3, state = ?4, priority = ?5, title = ?6, body = ?7, notes = ?8, updated_at = ?9
         WHERE project = ?1 AND id = ?2",
        params![
            record.project,
            record.id,
            record.kind.as_str(),
            record.state.as_str(),
            record.priority,
            record.title,
            record.body,
            record.notes,
            sqlite_i64_from_u64(record.updated_at_unix_seconds)?,
        ],
    )?;
    Ok(())
}

fn select_issue(connection: &Connection, project: &str, id: &str) -> Result<Option<IssueRecord>> {
    let mut record = connection
        .query_row(
            "SELECT id, project, kind, state, priority, title, body, notes, created_at, updated_at FROM issues WHERE project = ?1 AND id = ?2",
            params![project, id],
            row_to_issue_record,
        )
        .optional()
        .map_err(MezError::from)?;
    if let Some(record) = record.as_mut() {
        record.depends_on = issue_dependencies_for_record(connection, project, &record.id)?;
    }
    Ok(record)
}

fn issue_record_revision(record: &IssueRecord) -> String {
    let mut hasher = Sha256::new();
    hash_revision_field(&mut hasher, &record.id);
    hash_revision_field(&mut hasher, &record.project);
    hash_revision_field(&mut hasher, record.kind.as_str());
    hash_revision_field(&mut hasher, record.state.as_str());
    hash_revision_field(&mut hasher, &record.priority.to_string());
    hash_revision_field(&mut hasher, &record.title);
    hash_optional_revision_field(&mut hasher, record.body.as_deref());
    hash_optional_revision_field(&mut hasher, record.notes.as_deref());
    let mut dependencies = record.depends_on.iter().collect::<Vec<_>>();
    dependencies.sort();
    hash_revision_field(&mut hasher, &dependencies.len().to_string());
    for dependency in dependencies {
        hash_revision_field(&mut hasher, dependency);
    }
    hash_revision_field(&mut hasher, &record.created_at_unix_seconds.to_string());
    hash_revision_field(&mut hasher, &record.updated_at_unix_seconds.to_string());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hash_revision_field(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

fn hash_optional_revision_field(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hash_revision_field(hasher, value);
        }
        None => hasher.update([0]),
    }
}

fn validate_revision_token(value: &str, name: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(MezError::invalid_args(format!(
            "{name} must be a lowercase SHA-256 digest"
        )));
    }
    Ok(())
}

fn load_issue_dependencies(
    connection: &Connection,
    project: &str,
    records: &mut [IssueRecord],
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let record_indexes = records
        .iter()
        .enumerate()
        .map(|(index, record)| (record.id.clone(), index))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut statement = connection.prepare(
        "SELECT issue_id, depends_on_id FROM issue_dependencies
         WHERE project = ?1 ORDER BY issue_id ASC, depends_on_id ASC",
    )?;
    let dependencies = statement.query_map([project], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for dependency in dependencies {
        let (issue_id, depends_on_id) = dependency?;
        if let Some(index) = record_indexes.get(issue_id.as_str()).copied() {
            records[index].depends_on.push(depends_on_id);
        }
    }
    Ok(())
}

/// Loads dependencies for one browser page without scanning unrelated projects
/// or issuing one query per visible record.
fn load_issue_browser_dependencies(
    connection: &Connection,
    records: &mut [IssueRecord],
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut indexes = BTreeMap::new();
    let mut ids_by_project = BTreeMap::<String, Vec<String>>::new();
    for (index, record) in records.iter().enumerate() {
        indexes.insert((record.project.clone(), record.id.clone()), index);
        ids_by_project
            .entry(record.project.clone())
            .or_default()
            .push(record.id.clone());
    }
    let mut clauses = Vec::new();
    let mut parameters = Vec::new();
    for (project, ids) in ids_by_project {
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        clauses.push(format!("(project = ? AND issue_id IN ({placeholders}))"));
        parameters.push(project);
        parameters.extend(ids);
    }
    let sql = format!(
        "SELECT project, issue_id, depends_on_id FROM issue_dependencies WHERE {} ORDER BY project ASC, issue_id ASC, depends_on_id ASC",
        clauses.join(" OR ")
    );
    let mut statement = connection.prepare(&sql)?;
    let dependencies = statement.query_map(params_from_iter(parameters.iter()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for dependency in dependencies {
        let (project, issue_id, depends_on_id) = dependency?;
        if let Some(index) = indexes.get(&(project, issue_id)).copied() {
            records[index].depends_on.push(depends_on_id);
        }
    }
    Ok(())
}

fn issue_dependencies_for_record(
    connection: &Connection,
    project: &str,
    issue_id: &str,
) -> Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT depends_on_id FROM issue_dependencies WHERE project = ?1 AND issue_id = ?2 ORDER BY depends_on_id ASC",
    )?;
    let rows = statement.query_map(params![project, issue_id], |row| row.get::<_, String>(0))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(MezError::from)
}

fn validate_issue_dependency_targets(
    connection: &Connection,
    project: &str,
    depends_on: &[String],
) -> Result<()> {
    for dependency_id in depends_on {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE project = ?1 AND id = ?2)",
            params![project, dependency_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(MezError::invalid_args(format!(
                "issue dependency `{dependency_id}` does not exist in this project"
            )));
        }
    }
    Ok(())
}

/// Checks the final graph inside the write transaction. Follow resolved
/// intermediates too: a prerequisite farther upstream may have been reopened.
fn ensure_issue_prerequisites_resolved(
    connection: &Connection,
    project: &str,
    issue_id: &str,
) -> std::result::Result<(), IssueWriteError> {
    let mut statement = connection.prepare(
        "WITH RECURSIVE prerequisites(id) AS (
             SELECT depends_on_id FROM issue_dependencies WHERE project = ?1 AND issue_id = ?2
             UNION
             SELECT edge.depends_on_id FROM issue_dependencies AS edge
             JOIN prerequisites ON edge.issue_id = prerequisites.id WHERE edge.project = ?1
         )
         SELECT prerequisites.id FROM prerequisites
         JOIN issues ON issues.id = prerequisites.id AND issues.project = ?1
         WHERE issues.state <> 'resolved' ORDER BY prerequisites.id",
    )?;
    let rows = statement.query_map(params![project, issue_id], |row| row.get::<_, String>(0))?;
    let unresolved = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if !unresolved.is_empty() {
        return Err(IssueWriteError::UnresolvedPrerequisites {
            issue_id: issue_id.to_string(),
            blocking_issue_ids: unresolved,
        });
    }
    Ok(())
}

fn replace_issue_dependencies(
    connection: &Connection,
    project: &str,
    issue_id: &str,
    depends_on: &[String],
) -> Result<()> {
    connection.execute(
        "DELETE FROM issue_dependencies WHERE project = ?1 AND issue_id = ?2",
        params![project, issue_id],
    )?;
    for dependency_id in depends_on {
        connection.execute(
            "INSERT INTO issue_dependencies (project, issue_id, depends_on_id) VALUES (?1, ?2, ?3)",
            params![project, issue_id, dependency_id],
        )?;
    }
    Ok(())
}

fn ensure_no_issue_dependency_cycle(
    connection: &Connection,
    project: &str,
    issue_id: &str,
) -> Result<()> {
    let mut visited = BTreeSet::new();
    if issue_dependency_path_reaches(connection, project, issue_id, issue_id, &mut visited)? {
        return Err(MezError::invalid_args(format!(
            "issue dependency cycle detected for `{issue_id}`"
        )));
    }
    Ok(())
}

fn issue_dependency_path_reaches(
    connection: &Connection,
    project: &str,
    current_id: &str,
    target_id: &str,
    visited: &mut BTreeSet<String>,
) -> Result<bool> {
    if !visited.insert(current_id.to_string()) {
        return Ok(false);
    }
    for dependency_id in issue_dependencies_for_record(connection, project, current_id)? {
        if dependency_id == target_id
            || issue_dependency_path_reaches(
                connection,
                project,
                &dependency_id,
                target_id,
                visited,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn project_glob_like_pattern(value: &str) -> String {
    let mut pattern = String::new();
    for character in value.chars() {
        match character {
            '*' => pattern.push('%'),
            '?' => pattern.push('_'),
            '\\' => pattern.push_str("\\\\"),
            '%' => pattern.push_str("\\%"),
            '_' => pattern.push_str("\\_"),
            other => pattern.push(other),
        }
    }
    pattern
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn sqlite_i64_from_u64(value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| MezError::invalid_args("issue timestamp exceeded SQLite range"))
}

fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(MezError::invalid_args("invalid issue timestamp")),
        )
    })
}

fn rusqlite_from_mez_error(error: MezError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}
