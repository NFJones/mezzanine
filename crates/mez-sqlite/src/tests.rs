use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Effective user the leaf tests present as the owning user.
fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

use rusqlite::Connection;

use super::*;

/// Allocates one unique temporary directory for a focused database test.
fn unique_temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "mez-shared-sqlite-{label}-{}-{nanos}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Reads one integer-valued pragma from an open connection.
fn pragma_i64(connection: &Connection, pragma: &str) -> i64 {
    connection.query_row(pragma, [], |row| row.get(0)).unwrap()
}

/// Reads one text-valued pragma from an open connection.
fn pragma_text(connection: &Connection, pragma: &str) -> String {
    connection.query_row(pragma, [], |row| row.get(0)).unwrap()
}

/// Reads the unix permission mode of one path.
#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Verifies the shared setup enables WAL, foreign keys, the bounded busy
/// timeout, and private file and directory permissions on a fresh database.
#[test]
fn shared_database_applies_pragmas_and_private_permissions() {
    let dir = unique_temp_dir("pragmas");
    let path = dir.join("store.sqlite");
    let (connection, state) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    assert_eq!(state, SharedSchemaState::Fresh);
    assert_eq!(pragma_text(&connection, "PRAGMA journal_mode"), "wal");
    assert_eq!(pragma_i64(&connection, "PRAGMA foreign_keys"), 1);
    assert_eq!(
        pragma_i64(&connection, "PRAGMA busy_timeout"),
        SHARED_BUSY_TIMEOUT_MS as i64
    );
    drop(connection);
    #[cfg(unix)]
    {
        assert_eq!(file_mode(&path), PRIVATE_FILE_MODE);
        assert_eq!(file_mode(&dir), PRIVATE_DIRECTORY_MODE);
    }
}

/// Verifies schema versions are published atomically with schema creation
/// and that mismatched versions are rejected with actionable errors.
#[test]
fn shared_database_rejects_mismatched_schema_versions() {
    let dir = unique_temp_dir("schema");
    let path = dir.join("store.sqlite");
    let (mut connection, state) = open_shared_database(&path, 3, Durability::WalNormal).unwrap();
    assert_eq!(state, SharedSchemaState::Fresh);
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    transaction
        .execute_batch("CREATE TABLE records (id INTEGER PRIMARY KEY);")
        .unwrap();
    set_schema_version(&transaction, 3).unwrap();
    transaction.commit().unwrap();
    drop(connection);

    let (connection, state) = open_shared_database(&path, 3, Durability::WalNormal).unwrap();
    assert_eq!(state, SharedSchemaState::Current);
    drop(connection);

    let (connection, _) = open_shared_database(&path, 3, Durability::WalNormal).unwrap();
    connection.execute_batch("PRAGMA user_version = 7").unwrap();
    drop(connection);
    let newer = open_shared_database(&path, 3, Durability::WalNormal).unwrap_err();
    assert!(newer.message().contains("newer than the supported version"));

    let (connection, _) = open_shared_database(&path, 7, Durability::WalNormal).unwrap();
    connection.execute_batch("PRAGMA user_version = 2").unwrap();
    drop(connection);
    let older = open_shared_database(&path, 7, Durability::WalNormal).unwrap_err();
    assert!(older.message().contains("run the store migration"));
}

/// Verifies a healthy database passes the integrity check and a corrupted
/// page file is reported instead of being read as valid data.
#[test]
fn shared_database_integrity_check_detects_corruption() {
    let dir = unique_temp_dir("integrity");
    let path = dir.join("store.sqlite");
    let (connection, _) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    connection
        .execute_batch("CREATE TABLE records (id INTEGER PRIMARY KEY);")
        .unwrap();
    integrity_check(&connection).unwrap();
    drop(connection);

    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push("-wal");
    let _ = fs::remove_file(PathBuf::from(sidecar));
    fs::write(&path, vec![0u8; 16_384]).unwrap();
    let corrupted = open_shared_database(&path, 1, Durability::WalNormal)
        .and_then(|(connection, _)| integrity_check(&connection));
    assert!(
        corrupted.is_err(),
        "a corrupted database must not report a healthy integrity check"
    );
}

/// Verifies one legacy import runs exactly once, records its marker, and
/// leaves both the database and the legacy file untouched when it fails.
#[test]
fn shared_database_imports_legacy_file_once() {
    let dir = unique_temp_dir("import");
    let path = dir.join("store.sqlite");
    let legacy = dir.join("store.tsv");
    fs::write(&legacy, "id\tname\n1\tfirst\n").unwrap();
    let (mut connection, _) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    connection
        .execute_batch("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT NOT NULL);")
        .unwrap();
    assert!(
        !migration_completed(&connection, "store-tsv").unwrap(),
        "a database without a marker table has not imported anything"
    );
    let imported = import_legacy_file_once(&mut connection, "store-tsv", |transaction| {
        transaction
            .execute("INSERT INTO records (id, name) VALUES (1, 'first')", [])
            .unwrap();
        Ok::<i64, MezSqliteError>(1)
    })
    .unwrap();
    assert_eq!(imported, Some(1));
    assert!(migration_completed(&connection, "store-tsv").unwrap());
    assert!(
        import_legacy_file_once(&mut connection, "store-tsv", |_| Ok::<i64, MezSqliteError>(
            0
        ))
        .unwrap()
        .is_none(),
        "a completed import is never repeated"
    );

    let failure = import_legacy_file_once(&mut connection, "store-tsv-failed", |transaction| {
        transaction
            .execute("INSERT INTO records (id, name) VALUES (2, 'second')", [])
            .unwrap();
        Err(MezSqliteError::invalid_state("legacy file is truncated"))
    });
    assert!(failure.is_err());
    assert!(!migration_completed(&connection, "store-tsv-failed").unwrap());
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM records", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1, "a failed import must roll back its rows");
    assert!(
        legacy.exists(),
        "the legacy file is never modified or removed"
    );
}

/// Verifies WAL readers observe committed state without blocking on an
/// uncommitted writer transaction.
#[test]
fn shared_database_wal_reader_does_not_block_writer() {
    let dir = unique_temp_dir("wal");
    let path = dir.join("store.sqlite");
    let (writer, _) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    writer
        .execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY);\n PRAGMA user_version = 1;")
        .unwrap();
    let (reader, state) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    assert_eq!(state, SharedSchemaState::Current);

    writer
        .execute_batch("BEGIN IMMEDIATE;\n INSERT INTO items (id) VALUES (1);")
        .unwrap();
    let visible: i64 = reader
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        visible, 0,
        "an uncommitted writer row is invisible and does not block the reader"
    );
    writer.execute_batch("COMMIT;").unwrap();
    let visible: i64 = reader
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        visible, 1,
        "committed writer rows become visible to readers"
    );
}

/// Verifies the export shape stays one line per row even when a field
/// contains tabs or newlines.
#[test]
fn shared_database_exports_escaped_tsv_rows() {
    let rendered = export_tsv(
        &["id", "text"],
        &[vec!["1".to_string(), "tab\tand\nnewline".to_string()]],
    );
    assert_eq!(rendered, "id\ttext\n1\ttab\\tand\\nnewline\n");
    assert_eq!(rendered.lines().count(), 2);
}

/// Verifies a contended writer is reported as a retryable busy failure so
/// callers can distinguish lock contention from corruption or misuse.
#[test]
fn shared_database_reports_busy_writes_as_retryable() {
    let dir = unique_temp_dir("busy");
    let path = dir.join("store.sqlite");
    let (holder, _) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    holder
        .execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY);\n PRAGMA user_version = 1;\n BEGIN IMMEDIATE;\n INSERT INTO items (id) VALUES (1);",
        )
        .unwrap();
    let (contender, _) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    contender.busy_timeout(Duration::from_millis(1)).unwrap();
    let error = contender
        .execute("INSERT INTO items (id) VALUES (2)", [])
        .map_err(database_error)
        .unwrap_err();
    assert!(
        error.message().contains("retry the request"),
        "busy contention must stay retryable: {}",
        error.message()
    );
    holder.execute_batch("COMMIT;").unwrap();
}

/// Verifies the read-only open used by inspection commands never creates a
/// database and rejects writes, so an export cannot create or migrate the
/// store it is printing.
#[test]
fn shared_database_read_only_open_never_writes() {
    let dir = unique_temp_dir("read-only");
    let path = dir.join("store.sqlite");
    assert!(
        open_shared_database_read_only(&path).unwrap().is_none(),
        "a missing database reports nothing to inspect"
    );
    assert!(
        !path.exists(),
        "a read-only open must not create the database file"
    );

    let (connection, _) = open_shared_database(&path, 1, Durability::WalNormal).unwrap();
    connection
        .execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY);\n PRAGMA user_version = 1;")
        .unwrap();
    drop(connection);

    let reader = open_shared_database_read_only(&path).unwrap().unwrap();
    let rows: i64 = reader
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    assert!(
        reader
            .execute("INSERT INTO items (id) VALUES (1)", [])
            .is_err(),
        "a read-only connection rejects writes"
    );
}

/// Verifies the legacy reader is descriptor-validated: a symlink, an
/// over-permissive file, and a directory all fail closed, a missing file
/// reports nothing to import, and a private file yields its bytes.
#[test]
fn shared_database_reads_legacy_files_through_validated_descriptors() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = unique_temp_dir("legacy-read");
    assert!(
        read_private_legacy_file(&dir.join("missing.json"), uid())
            .unwrap()
            .is_none(),
        "a missing legacy document reports nothing to import"
    );

    let private = dir.join("private.json");
    fs::write(&private, b"{\"a\":1}\n").unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(PRIVATE_FILE_MODE)).unwrap();
    assert_eq!(
        read_private_legacy_file(&private, uid()).unwrap().unwrap(),
        b"{\"a\":1}\n"
    );

    let shared = dir.join("shared.json");
    fs::write(&shared, b"{}").unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        read_private_legacy_file(&shared, uid()).is_err(),
        "a legacy document with group or other access must fail closed"
    );

    let linked = dir.join("linked.json");
    symlink(&private, &linked).unwrap();
    assert!(
        read_private_legacy_file(&linked, uid()).is_err(),
        "a symlinked legacy document must fail closed"
    );

    let directory = dir.join("directory.json");
    fs::create_dir(&directory).unwrap();
    assert!(
        read_private_legacy_file(&directory, uid()).is_err(),
        "a directory in place of a legacy document must fail closed"
    );
}
