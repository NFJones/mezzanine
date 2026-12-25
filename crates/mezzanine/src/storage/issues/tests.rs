//! Regression coverage for the SQLite issue store.
//!
//! These tests protect project/kind indexing, bounded querying, and scoped
//! deletion so every CLI, slash-command, and MAAP action surface can share the
//! same persistence contract.

use super::{
    CompareAndSwapIssueTextResult, IssueBrowserQuery, IssueKind, IssueQuery, IssueState,
    IssueStore, IssueTextField, IssueUpdate, NewIssueRecord, fs, issue_database_location,
};
use rusqlite::Connection;

fn temp_store(name: &str) -> IssueStore {
    let root = std::env::temp_dir().join(format!("mez-issue-store-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    IssueStore::new(root.join("issues.sqlite"))
}

/// Verifies issues are stored and filtered by project and kind.
#[test]
fn issue_store_adds_and_queries_by_project_and_kind() {
    let store = temp_store("query");
    let defect = store
        .add_issue(
            "/repo/a".to_string(),
            IssueKind::Defect,
            "Fix panic".to_string(),
            Some("panic in renderer".to_string()),
            None,
            10,
        )
        .unwrap();
    let _task = store
        .add_issue(
            "/repo/a".to_string(),
            IssueKind::Task,
            "Write docs".to_string(),
            None,
            None,
            11,
        )
        .unwrap();
    let _other = store
        .add_issue(
            "/repo/b".to_string(),
            IssueKind::Defect,
            "Other defect".to_string(),
            None,
            None,
            12,
        )
        .unwrap();

    let results = store
        .query_issues(
            &IssueQuery::new(
                "/repo/a".to_string(),
                Some(IssueKind::Defect),
                Some("panic".to_string()),
                Some(10),
            )
            .unwrap(),
        )
        .unwrap();

    assert_eq!(results, vec![defect]);
}

/// Verifies broad issue discovery includes both kinds in each active state
/// while excluding rows belonging to another project.
///
/// Broad fix-issues discovery must retain tasks as well as defects in each
/// active state. Descriptive text is a real filter, not a project selector;
/// narrowing kind or text must not masquerade as an empty project catalog.
#[test]
fn issue_store_broad_discovery_keeps_mixed_kinds_and_isolates_projects() {
    let store = temp_store("broad-discovery");
    for project in ["/repo/current", "/repo/other"] {
        for state in [IssueState::InProgress, IssueState::Open] {
            for kind in [IssueKind::Task, IssueKind::Defect] {
                store
                    .add_issue_with_dependencies(
                        NewIssueRecord {
                            project: project.to_string(),
                            kind,
                            state: Some(state),
                            priority: 10,
                            title: format!("{} {} work", state.as_str(), kind.as_str()),
                            body: None,
                            notes: None,
                            depends_on: Vec::new(),
                        },
                        10,
                    )
                    .unwrap();
            }
        }
    }
    for state in [IssueState::InProgress, IssueState::Open] {
        let broad = IssueQuery::new_with_state(
            "/repo/current".to_string(),
            None,
            Some(state),
            None,
            Some(200),
        )
        .unwrap();
        let records = store.query_issues(&broad).unwrap();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record.project == "/repo/current" && record.state == state)
        );
        assert!(records.iter().any(|record| record.kind == IssueKind::Task));
        assert!(
            records
                .iter()
                .any(|record| record.kind == IssueKind::Defect)
        );
        let mut narrow = broad.clone();
        narrow.kind = Some(IssueKind::Defect);
        assert_eq!(store.query_issues(&narrow).unwrap().len(), 1);
        narrow.kind = None;
        narrow.text = Some(format!("{} query with project scope", state.as_str()));
        assert!(store.query_issues(&narrow).unwrap().is_empty());
        assert_eq!(store.query_issues(&broad).unwrap(), records);
    }
}

/// Verifies project issue text queries match full and partial UUIDs while
/// preserving kind, state, and no-match filtering behavior.
#[test]
fn issue_store_query_matches_issue_uuid_text() {
    let store = temp_store("query-uuid");
    let issue = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "UUID lookup target".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    let _other = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Defect,
            "Unrelated issue".to_string(),
            None,
            None,
            11,
        )
        .unwrap();
    let resolved = store
        .update_issue(
            "/repo".to_string(),
            issue.id.clone(),
            IssueUpdate {
                state: Some(IssueState::Resolved),
                ..IssueUpdate::default()
            },
            20,
        )
        .unwrap()
        .record
        .unwrap();

    let full_id_results = store
        .query_issues(
            &IssueQuery::new_with_state(
                "/repo".to_string(),
                Some(IssueKind::Task),
                Some(IssueState::Resolved),
                Some(resolved.id.clone()),
                Some(1),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(full_id_results, vec![resolved.clone()]);

    let partial_id_results = store
        .query_issues(
            &IssueQuery::new_with_state(
                "/repo".to_string(),
                None,
                Some(IssueState::Resolved),
                Some(resolved.id[..8].to_string()),
                Some(10),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(partial_id_results, vec![resolved]);

    let no_match = store
        .query_issues(
            &IssueQuery::new_with_state(
                "/repo".to_string(),
                None,
                None,
                Some("00000000-0000-0000-0000-000000000000".to_string()),
                Some(10),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(no_match.is_empty());
}

/// Verifies issue state defaults to open, resolved issues remain queryable, and
/// default work queries exclude resolved issue history.
#[test]
fn issue_store_defaults_to_open_and_filters_resolved_state() {
    let store = temp_store("state");
    let issue = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Track state".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    assert_eq!(issue.state, IssueState::Open);

    let resolved = store
        .update_issue(
            "/repo".to_string(),
            issue.id.clone(),
            IssueUpdate {
                state: Some(IssueState::Resolved),
                ..IssueUpdate::default()
            },
            20,
        )
        .unwrap()
        .record
        .unwrap();
    assert_eq!(resolved.state, IssueState::Resolved);

    let default_results = store
        .query_issues(&IssueQuery::new("/repo".to_string(), None, None, Some(10)).unwrap())
        .unwrap();
    assert!(default_results.is_empty());

    let resolved_results = store
        .query_issues(
            &IssueQuery::new_with_state(
                "/repo".to_string(),
                None,
                Some(IssueState::Resolved),
                None,
                Some(10),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(resolved_results, vec![resolved]);
}

/// Verifies issue priority defaults to 10, persists explicit boundaries, and
/// can be the only field changed by an update.
#[test]
fn issue_store_persists_and_updates_bounded_priority() {
    let store = temp_store("priority");
    let defaulted = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Default priority".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    assert_eq!(defaulted.priority, 10);

    let explicit = store
        .add_issue_with_dependencies(
            NewIssueRecord {
                project: "/repo".to_string(),
                kind: IssueKind::Defect,
                state: None,
                priority: 100,
                title: "Explicit priority".to_string(),
                body: None,
                notes: None,
                depends_on: Vec::new(),
            },
            20,
        )
        .unwrap();
    assert_eq!(explicit.priority, 100);

    let updated = store
        .update_issue(
            "/repo".to_string(),
            explicit.id,
            IssueUpdate {
                priority: Some(0),
                ..IssueUpdate::default()
            },
            30,
        )
        .unwrap()
        .record
        .unwrap();
    assert_eq!(updated.priority, 0);
}

/// Verifies opening a legacy issue database preserves existing records while
/// expanding its state constraint to accept the in-progress lifecycle state.
#[test]
fn issue_store_migrates_legacy_state_constraint_for_in_progress() {
    let store = temp_store("legacy-in-progress-state");
    fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    let connection = Connection::open(store.path()).unwrap();
    connection
        .execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE issues (
                 id TEXT PRIMARY KEY NOT NULL,
                 project TEXT NOT NULL,
                 kind TEXT NOT NULL CHECK (kind IN ('defect', 'task')),
                 state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'resolved')),
                 title TEXT NOT NULL,
                 body TEXT,
                 notes TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE issue_dependencies (
                 project TEXT NOT NULL,
                 issue_id TEXT NOT NULL,
                 depends_on_id TEXT NOT NULL,
                 PRIMARY KEY (project, issue_id, depends_on_id),
                 FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE,
                 FOREIGN KEY (depends_on_id) REFERENCES issues(id) ON DELETE CASCADE
             );
             INSERT INTO issues
                 (id, project, kind, state, title, body, notes, created_at, updated_at)
             VALUES
                 ('legacy-open', '/repo', 'task', 'open', 'Legacy open', NULL, NULL, 10, 10),
                 ('legacy-resolved', '/repo', 'defect', 'resolved', 'Legacy resolved', NULL, NULL, 11, 11);",
        )
        .unwrap();
    drop(connection);

    let updated = store
        .update_issue(
            "/repo".to_string(),
            "legacy-open".to_string(),
            IssueUpdate {
                state: Some(IssueState::InProgress),
                ..IssueUpdate::default()
            },
            20,
        )
        .unwrap()
        .record
        .unwrap();

    assert_eq!(updated.state, IssueState::InProgress);
    assert_eq!(updated.priority, 10);
    assert_eq!(
        store
            .get_issue("/repo".to_string(), "legacy-resolved".to_string())
            .unwrap()
            .unwrap()
            .priority,
        10
    );
    assert_eq!(
        store
            .query_issues(
                &IssueQuery::new_with_state(
                    "/repo".to_string(),
                    None,
                    Some(IssueState::InProgress),
                    None,
                    Some(10),
                )
                .unwrap(),
            )
            .unwrap(),
        vec![updated]
    );
}

/// Verifies query limits are bounded and ordered by recent updates.
#[test]
fn issue_store_query_limit_bounds_results() {
    let store = temp_store("limit");
    for index in 0..3 {
        store
            .add_issue(
                "/repo".to_string(),
                IssueKind::Task,
                format!("Task {index}"),
                None,
                None,
                10 + index,
            )
            .unwrap();
    }

    let results = store
        .query_issues(&IssueQuery::new("/repo".to_string(), None, None, Some(2)).unwrap())
        .unwrap();

    assert_eq!(results.len(), 2);
    assert_eq!(results[0].title, "Task 2");
    assert_eq!(results[1].title, "Task 1");
}

/// Verifies browser queries can filter across matching project globs while
/// keeping open issues as the default work surface.
#[test]
fn issue_store_browser_query_filters_by_project_glob_and_open_state() {
    let store = temp_store("browser-project-glob");
    let current_open = store
        .add_issue(
            "/repo/current".to_string(),
            IssueKind::Task,
            "Current open".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    let resolved = store
        .add_issue(
            "/repo/current".to_string(),
            IssueKind::Task,
            "Current resolved".to_string(),
            None,
            None,
            11,
        )
        .unwrap();
    store
        .update_issue(
            "/repo/current".to_string(),
            resolved.id,
            IssueUpdate {
                state: Some(IssueState::Resolved),
                ..IssueUpdate::default()
            },
            20,
        )
        .unwrap();
    let sibling_open = store
        .add_issue(
            "/repo/other".to_string(),
            IssueKind::Defect,
            "Sibling open".to_string(),
            None,
            None,
            12,
        )
        .unwrap();

    let results = store
        .query_issue_browser(
            &IssueBrowserQuery::new(
                Some("/repo/*".to_string()),
                None,
                Some(IssueState::Open),
                None,
                Some(100),
            )
            .unwrap(),
        )
        .unwrap();

    assert_eq!(results, vec![sibling_open, current_open]);
}

/// Verifies browser queries search title and body text, then keep bounded
/// results ordered by recent updates.
#[test]
fn issue_store_browser_query_matches_text_and_respects_limit() {
    let store = temp_store("browser-text");
    let body_match = store
        .add_issue(
            "/repo/a".to_string(),
            IssueKind::Task,
            "Unrelated title".to_string(),
            Some("panic happens in renderer".to_string()),
            None,
            10,
        )
        .unwrap();
    let newer_title_match = store
        .add_issue(
            "/repo/b".to_string(),
            IssueKind::Task,
            "Panic follow-up".to_string(),
            None,
            None,
            20,
        )
        .unwrap();
    let _non_match = store
        .add_issue(
            "/repo/c".to_string(),
            IssueKind::Task,
            "Docs only".to_string(),
            None,
            None,
            30,
        )
        .unwrap();

    let results = store
        .query_issue_browser(
            &IssueBrowserQuery::new(
                None,
                None,
                Some(IssueState::Open),
                Some("panic".to_string()),
                Some(1),
            )
            .unwrap(),
        )
        .unwrap();

    assert_eq!(results, vec![newer_title_match.clone()]);
    assert!(results[0].body.is_none());
    assert!(results[0].notes.is_none());

    let expanded = store
        .query_issue_browser(
            &IssueBrowserQuery::new(
                None,
                None,
                Some(IssueState::Open),
                Some("panic".to_string()),
                Some(100),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(expanded.len(), 2);
    assert_eq!(expanded[0].id, newer_title_match.id);
    assert_eq!(expanded[1].id, body_match.id);
    assert!(expanded.iter().all(|record| record.body.is_none()));
    assert!(expanded.iter().all(|record| record.notes.is_none()));
}

/// Verifies browser summaries omit detail payloads while hydrating only the
/// dependencies belonging to the selected result page.
#[test]
fn issue_store_browser_query_loads_page_scoped_dependencies() {
    let store = temp_store("browser-page-dependencies");
    let prerequisite = store
        .add_issue(
            "/repo/current".to_string(),
            IssueKind::Task,
            "Prerequisite".to_string(),
            Some("large prerequisite body".repeat(128)),
            Some("private prerequisite notes".repeat(128)),
            10,
        )
        .unwrap();
    let dependent = store
        .add_issue_with_dependencies(
            NewIssueRecord {
                project: "/repo/current".to_string(),
                kind: IssueKind::Task,
                state: None,
                priority: mez_agent::issues::DEFAULT_ISSUE_PRIORITY,
                title: "Dependent".to_string(),
                body: Some("large dependent body".repeat(128)),
                notes: Some("private dependent notes".repeat(128)),
                depends_on: vec![prerequisite.id.clone()],
            },
            20,
        )
        .unwrap();

    let records = store
        .query_issue_browser(
            &IssueBrowserQuery::new(
                Some("/repo/current".to_string()),
                None,
                Some(IssueState::Open),
                None,
                Some(1),
            )
            .unwrap(),
        )
        .unwrap();

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, dependent.id);
    assert_eq!(records[0].depends_on, vec![prerequisite.id]);
    assert!(records[0].body.is_none());
    assert!(records[0].notes.is_none());
}

/// Verifies active-only browser queries exclude resolved rows before applying
/// their limit, so recent resolutions cannot hide older active work.
#[test]
fn issue_store_browser_query_excludes_resolved_before_limit() {
    let store = temp_store("browser-active-before-limit");
    let first_open = store
        .add_issue(
            "/repo/current".to_string(),
            IssueKind::Task,
            "First active issue".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    let second_open = store
        .add_issue(
            "/repo/current".to_string(),
            IssueKind::Defect,
            "Second active issue".to_string(),
            None,
            None,
            11,
        )
        .unwrap();
    for index in 0..101_u64 {
        let resolved = store
            .add_issue(
                "/repo/current".to_string(),
                IssueKind::Task,
                format!("Recent resolution {index}"),
                None,
                None,
                100 + index,
            )
            .unwrap();
        store
            .update_issue(
                "/repo/current".to_string(),
                resolved.id,
                IssueUpdate {
                    state: Some(IssueState::Resolved),
                    ..IssueUpdate::default()
                },
                1_000 + index,
            )
            .unwrap();
    }

    let results = store
        .query_issue_browser(
            &IssueBrowserQuery::new(None, None, None, None, Some(2))
                .unwrap()
                .excluding_resolved(),
        )
        .unwrap();

    assert_eq!(results, vec![second_open, first_open]);
}

/// Verifies deletion is scoped by project so equal ids cannot remove records
/// from another project key.
#[test]
fn issue_store_delete_requires_matching_project() {
    let store = temp_store("delete");
    let issue = store
        .add_issue(
            "/repo/a".to_string(),
            IssueKind::Defect,
            "Fix leak".to_string(),
            None,
            None,
            10,
        )
        .unwrap();

    let miss = store
        .delete_issue("/repo/b".to_string(), issue.id.clone())
        .unwrap();
    assert!(!miss.deleted);

    let hit = store
        .delete_issue("/repo/a".to_string(), issue.id.clone())
        .unwrap();
    assert!(hit.deleted);
    assert!(
        store
            .query_issues(&IssueQuery::new("/repo/a".to_string(), None, None, Some(10)).unwrap())
            .unwrap()
            .is_empty()
    );
}

/// Verifies notes are persisted, updated, cleared, and used to refresh the
/// issue's update timestamp without changing the original description body.
#[test]
fn issue_store_persists_and_updates_notes() {
    let store = temp_store("notes");
    let issue = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Track rollout".to_string(),
            Some("Initial scope".to_string()),
            Some("Started investigation".to_string()),
            10,
        )
        .unwrap();
    assert_eq!(issue.notes.as_deref(), Some("Started investigation"));

    let updated = store
        .update_issue(
            "/repo".to_string(),
            issue.id.clone(),
            IssueUpdate {
                notes: Some("Validated storage path".to_string()),
                ..IssueUpdate::default()
            },
            20,
        )
        .unwrap();
    let record = updated.record.unwrap();
    assert!(updated.updated);
    assert_eq!(record.body.as_deref(), Some("Initial scope"));
    assert_eq!(record.notes.as_deref(), Some("Validated storage path"));
    assert_eq!(record.updated_at_unix_seconds, 20);

    let cleared = store
        .update_issue(
            "/repo".to_string(),
            issue.id.clone(),
            IssueUpdate {
                clear_notes: true,
                ..IssueUpdate::default()
            },
            30,
        )
        .unwrap()
        .record
        .unwrap();
    assert_eq!(cleared.notes, None);
    assert_eq!(cleared.updated_at_unix_seconds, 30);
}

/// Verifies issue prose compare-and-swap uses a full-record token rather than
/// second-resolution timestamps and distinguishes stale and deleted targets.
#[test]
fn issue_store_compare_and_swap_text_rejects_same_timestamp_changes_and_deletion() {
    let store = temp_store("text-cas");
    let issue = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Edit durable prose".to_string(),
            Some("body before".to_string()),
            Some("notes before".to_string()),
            10,
        )
        .unwrap();
    let revision = store.issue_revision(&issue).unwrap();

    let structured_change = store
        .update_issue(
            "/repo".to_string(),
            issue.id.clone(),
            IssueUpdate {
                priority: Some(90),
                ..IssueUpdate::default()
            },
            10,
        )
        .unwrap()
        .record
        .unwrap();
    assert_eq!(structured_change.updated_at_unix_seconds, 10);
    let stale = store
        .compare_and_swap_issue_text(
            "/repo",
            &issue.id,
            IssueTextField::Body,
            &revision,
            Some("body after".to_string()),
            10,
        )
        .unwrap();
    assert!(matches!(stale, CompareAndSwapIssueTextResult::Stale { .. }));
    assert_eq!(
        store
            .get_issue("/repo".to_string(), issue.id.clone())
            .unwrap()
            .unwrap()
            .body
            .as_deref(),
        Some("body before")
    );

    let current_revision = store.issue_revision(&structured_change).unwrap();
    let updated = store
        .compare_and_swap_issue_text(
            "/repo",
            &issue.id,
            IssueTextField::Notes,
            &current_revision,
            Some("notes after".to_string()),
            11,
        )
        .unwrap();
    let CompareAndSwapIssueTextResult::Updated(updated) = updated else {
        panic!("current revision should update issue notes");
    };
    assert_eq!(updated.body.as_deref(), Some("body before"));
    assert_eq!(updated.notes.as_deref(), Some("notes after"));
    assert_eq!(updated.priority, 90);

    store
        .delete_issue("/repo".to_string(), issue.id.clone())
        .unwrap();
    let deleted = store
        .compare_and_swap_issue_text(
            "/repo",
            &issue.id,
            IssueTextField::Body,
            &store.issue_revision(&updated).unwrap(),
            Some("must not recreate".to_string()),
            12,
        )
        .unwrap();
    assert_eq!(deleted, CompareAndSwapIssueTextResult::Deleted);
}

/// Verifies issue dependencies persist, query with records, and reject cycles.
///
/// Native dependency support is used by agents to choose a valid work order for
/// split tasks. The store must reject nonexistent dependencies and dependency
/// cycles so higher-level issue actions can trust the returned graph.
#[test]
fn issue_store_persists_dependencies_and_rejects_cycles() {
    let store = temp_store("dependencies");
    let prerequisite = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Implement storage".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    let dependent = store
        .add_issue_with_dependencies(
            NewIssueRecord {
                project: "/repo".to_string(),
                kind: IssueKind::Task,
                state: None,
                priority: mez_agent::issues::DEFAULT_ISSUE_PRIORITY,
                title: "Teach skills".to_string(),
                body: None,
                notes: None,
                depends_on: vec![prerequisite.id.clone()],
            },
            20,
        )
        .unwrap();

    assert_eq!(dependent.depends_on, vec![prerequisite.id.clone()]);
    let queried = store
        .query_issues(&IssueQuery::new("/repo".to_string(), None, None, Some(10)).unwrap())
        .unwrap();
    assert!(
        queried.iter().any(|record| record.id == dependent.id
            && record.depends_on == vec![prerequisite.id.clone()])
    );

    let missing = store.add_issue_with_dependencies(
        NewIssueRecord {
            project: "/repo".to_string(),
            kind: IssueKind::Task,
            state: None,
            priority: mez_agent::issues::DEFAULT_ISSUE_PRIORITY,
            title: "Blocked by missing issue".to_string(),
            body: None,
            notes: None,
            depends_on: vec!["missing".to_string()],
        },
        30,
    );
    let missing = super::MezError::from(missing.unwrap_err());
    assert!(
        missing
            .message()
            .contains("issue dependency `missing` does not exist"),
        "{missing}"
    );
    let after_missing = store
        .query_issues(&IssueQuery::new("/repo".to_string(), None, None, Some(10)).unwrap())
        .unwrap();
    assert_eq!(after_missing.len(), 2);
    assert!(
        after_missing
            .iter()
            .all(|record| record.title != "Blocked by missing issue")
    );

    let cycle = store.update_issue(
        "/repo".to_string(),
        prerequisite.id.clone(),
        IssueUpdate {
            depends_on: Some(vec![dependent.id.clone()]),
            ..IssueUpdate::default()
        },
        40,
    );
    let cycle = super::MezError::from(cycle.unwrap_err());
    assert!(cycle.message().contains(&prerequisite.id), "{cycle}");
    assert!(
        store
            .query_issues(&IssueQuery::new("/repo".to_string(), None, None, Some(10)).unwrap())
            .unwrap()
            .iter()
            .find(|record| record.id == prerequisite.id)
            .is_some_and(|record| record.depends_on.is_empty())
    );
}

/// Closure checks the final graph and leaves rejected writes unapplied.
#[test]
fn issue_store_resolution_requires_all_prerequisites() {
    let store = temp_store("resolve-dependencies");
    let project = "/repo".to_string();
    let create = |title: &str, state, depends_on| {
        store.add_issue_with_dependencies(
            NewIssueRecord {
                project: project.clone(),
                kind: IssueKind::Task,
                state,
                priority: mez_agent::issues::DEFAULT_ISSUE_PRIORITY,
                title: title.to_string(),
                body: None,
                notes: None,
                depends_on,
            },
            10,
        )
    };
    let root = create("Producer", None, vec![]).unwrap();
    let change = |id: &str, state| {
        store.update_issue(
            project.clone(),
            id.to_string(),
            IssueUpdate {
                state: Some(state),
                ..IssueUpdate::default()
            },
            20,
        )
    };
    let refused = create(
        "Rejected creation",
        Some(IssueState::Resolved),
        vec![root.id.clone()],
    )
    .unwrap_err();
    let (diagnostic, blockers) = refused.into_error_and_blockers();
    assert_eq!(blockers, Some(vec![root.id.clone()]));
    assert_eq!(diagnostic.kind(), crate::error::MezErrorKind::InvalidArgs);
    assert!(diagnostic.message().ends_with(&root.id), "{diagnostic}");
    let records = store
        .query_issues(
            &IssueQuery::new_with_state(project.clone(), None, None, None, Some(10)).unwrap(),
        )
        .unwrap();
    assert_eq!(records, vec![root.clone()]);

    let middle = create("Intermediate", None, vec![root.id.clone()]).unwrap();
    let in_progress = change(&middle.id, IssueState::InProgress).unwrap().record;
    let refused = change(&middle.id, IssueState::Resolved).unwrap_err();
    assert_eq!(
        refused.into_error_and_blockers().1,
        Some(vec![root.id.clone()])
    );
    assert_eq!(
        store.get_issue(project.clone(), middle.id.clone()).unwrap(),
        in_progress
    );

    change(&root.id, IssueState::Resolved).unwrap();
    change(&middle.id, IssueState::Resolved).unwrap();
    let leaf = create(
        "Consumer",
        Some(IssueState::Resolved),
        vec![middle.id.clone()],
    )
    .unwrap();
    change(&root.id, IssueState::Open).unwrap();
    let refused = change(&leaf.id, IssueState::Resolved).unwrap_err();
    assert_eq!(
        refused.into_error_and_blockers().1,
        Some(vec![root.id.clone()])
    );
    assert_eq!(
        store.get_issue(project.clone(), leaf.id.clone()).unwrap(),
        Some(leaf.clone())
    );

    let replacement = create("Replacement", None, vec![]).unwrap();
    let refused = store
        .update_issue(
            project.clone(),
            leaf.id.clone(),
            IssueUpdate {
                title: Some("Must roll back".to_string()),
                notes: Some("Must also roll back".to_string()),
                depends_on: Some(vec![middle.id.clone(), replacement.id.clone()]),
                ..IssueUpdate::default()
            },
            30,
        )
        .unwrap_err();
    let mut expected = vec![root.id.clone(), replacement.id];
    expected.sort();
    assert_eq!(refused.into_error_and_blockers().1, Some(expected));
    assert_eq!(
        store.get_issue(project.clone(), leaf.id.clone()).unwrap(),
        Some(leaf)
    );

    let independent = create("Independent", None, vec![root.id.clone()]).unwrap();
    store
        .update_issue(
            project,
            independent.id,
            IssueUpdate {
                state: Some(IssueState::Resolved),
                clear_depends_on: true,
                ..IssueUpdate::default()
            },
            40,
        )
        .unwrap();
}

/// Verifies an open dependent protects its prerequisite from deletion while a
/// resolved dependent no longer blocks cleanup of the prerequisite record.
#[test]
fn issue_store_delete_rejects_open_dependents_and_allows_resolved_dependents() {
    let store = temp_store("delete-dependencies");
    let prerequisite = store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Implement storage".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    let dependent = store
        .add_issue_with_dependencies(
            NewIssueRecord {
                project: "/repo".to_string(),
                kind: IssueKind::Task,
                state: None,
                priority: mez_agent::issues::DEFAULT_ISSUE_PRIORITY,
                title: "Teach skills".to_string(),
                body: None,
                notes: None,
                depends_on: vec![prerequisite.id.clone()],
            },
            20,
        )
        .unwrap();

    let blocked = store.delete_issue("/repo".to_string(), prerequisite.id.clone());
    assert!(blocked.is_err());
    assert!(
        blocked
            .unwrap_err()
            .message()
            .contains(dependent.id.as_str())
    );

    store
        .update_issue(
            "/repo".to_string(),
            prerequisite.id.clone(),
            IssueUpdate {
                state: Some(IssueState::Resolved),
                ..IssueUpdate::default()
            },
            25,
        )
        .unwrap();
    store
        .update_issue(
            "/repo".to_string(),
            dependent.id,
            IssueUpdate {
                state: Some(IssueState::Resolved),
                ..IssueUpdate::default()
            },
            30,
        )
        .unwrap();
    assert!(
        store
            .delete_issue("/repo".to_string(), prerequisite.id)
            .unwrap()
            .deleted
    );
}

/// Verifies existing databases without a notes column migrate in place and
/// preserve older issue rows with empty notes.
#[test]
fn issue_store_migrates_old_schema_to_notes_column() {
    let root =
        std::env::temp_dir().join(format!("mez-issue-store-migration-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let path = root.join("issues.sqlite");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE issues (
                    id TEXT PRIMARY KEY NOT NULL,
                    project TEXT NOT NULL,
                    kind TEXT NOT NULL CHECK (kind IN ('defect', 'task')),
                    title TEXT NOT NULL,
                    body TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                INSERT INTO issues (id, project, kind, title, body, created_at, updated_at)
                VALUES ('old-id', '/repo', 'defect', 'Old issue', 'legacy body', 10, 10);",
            )
            .unwrap();
    }

    let store = IssueStore::new(&path);
    let results = store
        .query_issues(&IssueQuery::new("/repo".to_string(), None, None, Some(10)).unwrap())
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].notes, None);
    assert_eq!(results[0].priority, 10);
    let updated = store
        .update_issue(
            "/repo".to_string(),
            "old-id".to_string(),
            IssueUpdate {
                notes: Some("migrated note".to_string()),
                ..IssueUpdate::default()
            },
            20,
        )
        .unwrap()
        .record
        .unwrap();
    assert_eq!(updated.notes.as_deref(), Some("migrated note"));

    let _ = fs::remove_dir_all(root);
}

/// Verifies relative configured issue database paths remain Mezzanine-owned so
/// their parent directories are created and privatized under the config root.
#[test]
fn relative_configured_issue_database_path_manages_private_parent() {
    let root = std::env::temp_dir().join(format!(
        "mez-issue-store-relative-parent-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let database_path = issue_database_location(&root, Some("nested/issues.sqlite"));
    assert!(database_path.manages_private_parent());
    let store = IssueStore::from_database_path(database_path);

    store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Task,
            "Create owned parent".to_string(),
            None,
            None,
            10,
        )
        .unwrap();

    let parent = root.join("nested");
    assert!(parent.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies absolute configured issue database paths do not cause Mezzanine to
/// chmod or create caller-owned parent directories outside the config root.
#[test]
fn absolute_configured_issue_database_path_preserves_parent_permissions() {
    let root = std::env::temp_dir().join(format!(
        "mez-issue-store-absolute-parent-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let parent = root.join("external-parent");
    fs::create_dir_all(&parent).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let configured = parent.join("issues.sqlite");
    let configured = configured.to_str().unwrap();
    let database_path = issue_database_location(root.join("config"), Some(configured));
    assert!(!database_path.manages_private_parent());
    let store = IssueStore::from_database_path(database_path);

    store
        .add_issue(
            "/repo".to_string(),
            IssueKind::Defect,
            "Preserve caller parent".to_string(),
            None,
            None,
            10,
        )
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies project completion values are distinct, ignore empty storage rows,
/// and retain deterministic lexical ordering independent of issue recency.
#[test]
fn issue_store_lists_distinct_projects_in_lexical_order() {
    let store = temp_store("project-completion");
    for (project, title, timestamp) in [
        ("/repo/z", "Newest project", 30),
        ("/repo/a", "Oldest project", 10),
        ("/repo/z", "Duplicate project", 20),
    ] {
        store
            .add_issue(
                project.to_string(),
                IssueKind::Task,
                title.to_string(),
                None,
                None,
                timestamp,
            )
            .unwrap();
    }

    assert_eq!(
        store.list_issue_projects().unwrap(),
        vec!["/repo/a".to_string(), "/repo/z".to_string()]
    );
}
