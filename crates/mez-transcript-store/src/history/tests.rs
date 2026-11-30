//! Owner tests for the shared prompt-history database.

use super::*;

/// Allocates one unique temporary directory for a focused history test.
fn test_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "mez-history-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Verifies writer coordination follows the history database identity rather
/// than serializing independent transcript roots process-wide.
#[test]
fn history_writer_locks_are_scoped_to_the_database_root() {
    let first = test_root("writer-lock-first");
    let second = test_root("writer-lock-second");

    let first_lock = history_write_lock(&first);
    let first_clone_lock = history_write_lock(&first);
    let second_lock = history_write_lock(&second);

    assert!(Arc::ptr_eq(&first_lock, &first_clone_lock));
    assert!(!Arc::ptr_eq(&first_lock, &second_lock));

    drop((first_lock, first_clone_lock, second_lock));
    let _ = std::fs::remove_dir_all(first);
    let _ = std::fs::remove_dir_all(second);
}

/// A stored paste range that no longer decodes fails closed instead of being
/// served as history.
#[test]
fn history_read_fails_closed_on_a_malformed_stored_range() {
    let root = test_root("malformed-range");
    let entry = ReadlineHistoryEntry {
        text: "prompt with a range".to_string(),
        collapsed_paste_ranges: vec![ReadlinePasteRange { start: 7, end: 11 }],
    };
    assert!(append(&root, HistoryScope::Agent, &entry).unwrap());

    let connection = rusqlite::Connection::open(database_path(&root)).unwrap();
    connection
        .execute(
            "UPDATE history SET collapsed_paste_ranges = 'bogus' WHERE scope = 'agent'",
            [],
        )
        .unwrap();
    drop(connection);

    let error = read(&root, HistoryScope::Agent).unwrap_err();
    assert_eq!(
        error.kind(),
        crate::error::TranscriptStoreErrorKind::InvalidState
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A symlinked database path is refused rather than followed, for reads and
/// writes alike.
#[test]
fn history_rejects_a_symlinked_database_path() {
    use std::os::unix::fs::symlink;

    let root = test_root("symlink");
    symlink(root.join("missing-target"), database_path(&root)).unwrap();
    let entry = ReadlineHistoryEntry::literal("prompt");

    assert!(append(&root, HistoryScope::Agent, &entry).is_err());
    assert!(read(&root, HistoryScope::Agent).is_err());
    let _ = std::fs::remove_dir_all(root);
}

/// A scope whose single retained row already exceeds the byte budget is
/// emptied instead of keeping a row the read path would always trim.
#[test]
fn history_retention_empties_a_scope_that_cannot_fit_one_row() {
    let root = test_root("oversized-row");
    let oversized = "x".repeat(MAX_READLINE_HISTORY_BYTES + 1);
    assert!(
        append(
            &root,
            HistoryScope::Agent,
            &ReadlineHistoryEntry::literal("seed")
        )
        .unwrap()
    );

    let connection = rusqlite::Connection::open(database_path(&root)).unwrap();
    connection
        .execute(
            "UPDATE history SET text = ?1, collapsed_paste_ranges = '0:1' WHERE scope = 'agent'",
            params![oversized],
        )
        .unwrap();
    drop(connection);

    // The tail text matches, so the append only replaces the representation
    // and then trims a scope that cannot hold even one such row.
    assert!(
        append(
            &root,
            HistoryScope::Agent,
            &ReadlineHistoryEntry::literal(&oversized)
        )
        .unwrap()
    );
    let connection = rusqlite::Connection::open(database_path(&root)).unwrap();
    let rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM history WHERE scope = 'agent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(connection);
    assert_eq!(rows, 0, "the unfittable row is deleted, not filtered");
    assert!(read(&root, HistoryScope::Agent).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// A database file whose schema version is not published yet keeps readers on
/// the legacy files instead of failing them.
#[test]
fn history_read_falls_back_while_the_schema_version_is_unpublished() {
    let root = test_root("unpublished-schema");
    let entry = ReadlineHistoryEntry::literal("shared prompt");
    let row = encode_structured_prompt_history_entry(&entry).unwrap();
    std::fs::write(
        root.join(LEGACY_AGENT_HISTORY_FILE_NAME),
        format!("{row}\n"),
    )
    .unwrap();
    let connection = rusqlite::Connection::open(database_path(&root)).unwrap();
    connection
        .execute_batch("CREATE TABLE history (scope TEXT);")
        .unwrap();
    drop(connection);

    let entries = read(&root, HistoryScope::Agent).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "shared prompt");
    let _ = std::fs::remove_dir_all(root);
}

/// A dangling legacy symlink is nothing to export rather than an empty
/// section, while the database path keeps failing closed on a symlink.
#[test]
fn history_export_ignores_unreadable_legacy_symlinks() {
    use std::os::unix::fs::symlink;

    let root = test_root("export-symlink");
    symlink(
        root.join("missing-target"),
        root.join(LEGACY_AGENT_HISTORY_FILE_NAME),
    )
    .unwrap();
    assert!(
        export_tsv_read_only(&root).unwrap().is_none(),
        "a dangling legacy symlink is nothing to export"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Legacy rows import once in deterministic path order and are never reread.
#[test]
fn history_imports_legacy_files_once_in_sorted_order() {
    let root = test_root("legacy-import");
    std::fs::create_dir_all(root.join("conversation-b")).unwrap();
    std::fs::create_dir_all(root.join("conversation-a")).unwrap();
    let row = |text: &str| {
        encode_structured_prompt_history_entry(&ReadlineHistoryEntry::literal(text)).unwrap()
    };
    std::fs::write(
        root.join(LEGACY_AGENT_HISTORY_FILE_NAME),
        format!("{}\n{}\n", row("shared first"), row("shared first")),
    )
    .unwrap();
    std::fs::write(
        root.join("conversation-a")
            .join(LEGACY_AGENT_HISTORY_FILE_NAME),
        format!("{}\n{}\n", row("shared first"), row("from a")),
    )
    .unwrap();
    std::fs::write(
        root.join("conversation-b")
            .join(LEGACY_AGENT_HISTORY_FILE_NAME),
        format!("{}\n{}\n", row("from a"), row("from b")),
    )
    .unwrap();

    assert_eq!(
        read(&root, HistoryScope::Agent)
            .unwrap()
            .into_iter()
            .map(|entry| entry.text)
            .collect::<Vec<_>>(),
        vec!["shared first", "from a", "from b"]
    );
    assert!(
        !database_path(&root).exists(),
        "a read must not create the store"
    );

    assert!(
        append(
            &root,
            HistoryScope::Agent,
            &ReadlineHistoryEntry::literal("after import")
        )
        .unwrap()
    );
    std::fs::write(
        root.join("conversation-a")
            .join(LEGACY_AGENT_HISTORY_FILE_NAME),
        format!("{}\n", row("late legacy row")),
    )
    .unwrap();
    assert_eq!(
        read(&root, HistoryScope::Agent)
            .unwrap()
            .into_iter()
            .map(|entry| entry.text)
            .collect::<Vec<_>>(),
        vec!["shared first", "from a", "from b", "after import"]
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The export renders both scopes in the legacy sectioned shape.
#[test]
fn history_export_renders_both_scopes() {
    let root = test_root("export");
    let structured = ReadlineHistoryEntry {
        text: "pasted prompt".to_string(),
        collapsed_paste_ranges: vec![ReadlinePasteRange { start: 0, end: 6 }],
    };
    append(&root, HistoryScope::Agent, &structured).unwrap();
    append(
        &root,
        HistoryScope::Command,
        &ReadlineHistoryEntry::literal("help"),
    )
    .unwrap();

    let export = export_tsv_read_only(&root).unwrap().unwrap();
    assert!(export.starts_with("# agent\n"), "{export}");
    assert!(export.contains("\n# command\n"), "{export}");
    assert!(export.contains(&encode_structured_prompt_history_entry(&structured).unwrap()));
    assert!(export.contains(
        &encode_structured_prompt_history_entry(&ReadlineHistoryEntry::literal("help")).unwrap()
    ));
    let _ = std::fs::remove_dir_all(root);
}
