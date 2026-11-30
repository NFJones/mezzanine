//! Focused persisted context-document storage regressions.

use super::*;
use std::fs;

/// A context-document database that cannot be opened must keep the product
/// I/O error kind the pre-extraction repository produced.
#[test]
fn context_document_database_failures_keep_the_io_error_kind() {
    let root = std::env::temp_dir().join(format!(
        "mez-context-documents-io-kind-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let path = root.join("documents.sqlite");
    fs::write(&path, b"not a sqlite database").unwrap();
    let error = ContextDocumentStore::new(&path).list().unwrap_err();
    assert_eq!(error.kind(), crate::error::MezErrorKind::Io);
    let _ = fs::remove_dir_all(root);
}

/// A parent path that cannot become a directory is a filesystem failure, not a
/// state error, and keeps the operating-system diagnostic.
#[test]
fn context_document_parent_failures_keep_the_io_error_kind() {
    let root = std::env::temp_dir().join(format!(
        "mez-context-documents-parent-kind-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let blocking = root.join("blocked");
    fs::write(&blocking, b"a regular file where a directory is required").unwrap();
    let error = ContextDocumentStore::new(blocking.join("documents.sqlite"))
        .list()
        .unwrap_err();
    assert_eq!(error.kind(), crate::error::MezErrorKind::Io);
    assert!(
        error.io_kind().is_some(),
        "a filesystem failure keeps its operating-system error kind"
    );
    let _ = fs::remove_dir_all(root);
}

fn store(name: &str) -> (ContextDocumentStore, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "mez-context-documents-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    (
        ContextDocumentStore::new(root.join("documents.sqlite")),
        root,
    )
}

#[test]
fn context_documents_select_enabled_global_then_project_deterministically() {
    let (store, root) = store("selection");
    let project = "/repo/a";
    let project_document = store
        .create(
            ContextDocumentScope::Project {
                root: project.to_string(),
            },
            "Project".to_string(),
            "project context".to_string(),
            true,
            10,
        )
        .unwrap();
    let global_document = store
        .create(
            ContextDocumentScope::Global,
            "Global".to_string(),
            "global context".to_string(),
            true,
            10,
        )
        .unwrap();
    store
        .create(
            ContextDocumentScope::Project {
                root: "/repo/other".to_string(),
            },
            "Other".to_string(),
            "other context".to_string(),
            true,
            10,
        )
        .unwrap();
    store
        .create(
            ContextDocumentScope::Global,
            "Disabled".to_string(),
            "disabled context".to_string(),
            false,
            10,
        )
        .unwrap();

    let selected = store.select_enabled_for_project(project).unwrap();
    assert_eq!(selected.omitted, 0);
    assert_eq!(selected.documents.len(), 2);
    assert_eq!(selected.documents[0].id, global_document.id);
    assert_eq!(selected.documents[1].id, project_document.id);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn context_document_cas_rejects_same_timestamp_change_and_deletion() {
    let (store, root) = store("cas");
    let document = store
        .create(
            ContextDocumentScope::Global,
            "Editable".to_string(),
            "before".to_string(),
            true,
            10,
        )
        .unwrap();
    let revision = store.revision(&document).unwrap();
    let changed = store.set_enabled(&document.id, false, 10).unwrap().unwrap();
    let stale = store
        .compare_and_swap_content(&document.id, &revision, "after".to_string(), 10)
        .unwrap();
    assert!(matches!(
        stale,
        CompareAndSwapContextDocumentResult::Stale { .. }
    ));
    assert_eq!(
        store.inspect(&document.id).unwrap().unwrap().content,
        "before"
    );

    let current_revision = store.revision(&changed).unwrap();
    let updated = store
        .compare_and_swap_content(&document.id, &current_revision, "after".to_string(), 11)
        .unwrap();
    let CompareAndSwapContextDocumentResult::Updated(updated) = updated else {
        panic!("current revision should update the document");
    };
    assert_eq!(updated.content, "after");
    assert!(!updated.enabled);

    assert!(store.delete(&document.id).unwrap());
    assert_eq!(
        store
            .compare_and_swap_content(
                &document.id,
                &store.revision(&updated).unwrap(),
                "must not recreate".to_string(),
                12,
            )
            .unwrap(),
        CompareAndSwapContextDocumentResult::Deleted
    );
    let _ = fs::remove_dir_all(root);
}

/// A clock rollback must not invalidate an existing document or regress its
/// timestamp. Revision comparison still rejects stale editor content.
#[test]
fn context_document_mutations_preserve_timestamps_after_clock_rollback() {
    let (store, root) = store("clock-rollback");
    let document = store
        .create(
            ContextDocumentScope::Global,
            "Clock".to_string(),
            "before".to_string(),
            true,
            100,
        )
        .unwrap();
    let original_revision = store.revision(&document).unwrap();
    let disabled = store.set_enabled(&document.id, false, 90).unwrap().unwrap();
    assert_eq!(disabled.updated_at_unix_seconds, 100);
    assert!(matches!(
        store
            .compare_and_swap_content(&document.id, &original_revision, "stale".to_string(), 80)
            .unwrap(),
        CompareAndSwapContextDocumentResult::Stale { .. }
    ));
    let revision = store.revision(&disabled).unwrap();
    let CompareAndSwapContextDocumentResult::Updated(updated) = store
        .compare_and_swap_content(&document.id, &revision, "after".to_string(), 80)
        .unwrap()
    else {
        panic!("current revision must survive clock rollback");
    };
    assert_eq!(updated.updated_at_unix_seconds, 100);
    assert_eq!(updated.content, "after");
    assert!(!updated.enabled);
    assert_eq!(store.inspect(&document.id).unwrap().unwrap(), *updated);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn empty_context_document_requires_content_before_enablement() {
    let (store, root) = store("empty-enablement");
    let document = store
        .create(
            ContextDocumentScope::Global,
            "Empty draft".to_string(),
            String::new(),
            false,
            10,
        )
        .unwrap();

    assert!(store.set_enabled(&document.id, true, 11).is_err());
    let revision = store.revision(&document).unwrap();
    let updated = store
        .compare_and_swap_content(
            &document.id,
            &revision,
            "ready for future turns".to_string(),
            11,
        )
        .unwrap();
    let CompareAndSwapContextDocumentResult::Updated(updated) = updated else {
        panic!("content update should succeed");
    };
    assert!(!updated.enabled);
    assert!(
        store
            .set_enabled(&document.id, true, 12)
            .unwrap()
            .unwrap()
            .enabled
    );
    let _ = fs::remove_dir_all(root);
}
