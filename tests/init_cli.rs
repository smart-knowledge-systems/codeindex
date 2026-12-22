mod common;

use common::HermeticEnv;

use std::{path::Path, process::Command};

fn initialize(path: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .args(["init", "--db"])
        .arg(path)
        .output()
        .unwrap()
}

#[test]
fn opens_a_rust_index_twice_and_rejects_an_unrelated_database() {
    let scratch = tempfile::tempdir().unwrap();
    let index = scratch.path().join("rust.db");
    for _ in 0..2 {
        let result = initialize(&index);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["backend"], "sqlite");
        assert_eq!(report["schema_version"], 10);
    }

    let unrelated = scratch.path().join("unrelated.db");
    let connection = rusqlite::Connection::open(&unrelated).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE foreign_data (value TEXT); INSERT INTO foreign_data VALUES ('keep');",
        )
        .unwrap();
    let result = initialize(&unrelated);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let value: String = connection
        .query_row("SELECT value FROM foreign_data", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "keep");
    let identity: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .unwrap();
    assert_eq!(identity, 0);
}

#[test]
fn rejects_current_version_metadata_without_snapshot_tables() {
    let scratch = tempfile::tempdir().unwrap();
    let index = scratch.path().join("incomplete.db");
    let connection = rusqlite::Connection::open(&index).unwrap();
    connection
        .execute_batch(include_str!("../migrations/0001_index_metadata.sqlite.sql"))
        .unwrap();
    connection.pragma_update(None, "user_version", 10).unwrap();
    let result = initialize(&index);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("incomplete SQLite snapshot schema"));
}
