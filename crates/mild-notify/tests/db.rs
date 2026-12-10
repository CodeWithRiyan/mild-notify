//! SQLite connection settings from `mild_notify::db::connect`.

use mild_notify::db;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

async fn pragma(conn: &DatabaseConnection, name: &str) -> String {
    let row = conn
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!("PRAGMA {name}"),
        ))
        .await
        .unwrap()
        .unwrap();
    // journal_mode is text, busy_timeout and foreign_keys are integers.
    row.try_get_by_index::<String>(0)
        .or_else(|_| row.try_get_by_index::<i64>(0).map(|n| n.to_string()))
        .unwrap()
}

#[tokio::test]
async fn sqlite_file_uses_wal_busy_timeout_and_foreign_keys() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("db-pragmas");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("pragmas.db");

    let conn = db::connect(&format!("sqlite:{}?mode=rwc", file.display()))
        .await
        .unwrap();

    assert_eq!(pragma(&conn, "journal_mode").await, "wal");
    assert_eq!(pragma(&conn, "busy_timeout").await, "5000");
    assert_eq!(pragma(&conn, "foreign_keys").await, "1");
    conn.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_memory_connects_with_foreign_keys() {
    let conn = db::connect("sqlite::memory:").await.unwrap();
    // WAL needs a file; an in-memory database keeps its memory journal.
    assert_eq!(pragma(&conn, "journal_mode").await, "memory");
    assert_eq!(pragma(&conn, "busy_timeout").await, "5000");
    assert_eq!(pragma(&conn, "foreign_keys").await, "1");
}
