//! Shared helpers for integration tests.
//!
//! `test_db()` connects to `MILD_TEST_DATABASE_URL` through `mild_notify::db::connect`,
//! so tests use the same connection settings as the service. When the variable is
//! unset or empty it uses in-memory SQLite. `./ci.sh` runs the suite on SQLite and
//! PostgreSQL.
//!
//! Every call returns an empty database with no tables:
//! - `sqlite::memory:` gives each connection pool a private database.
//! - PostgreSQL gets a fresh schema per call (`search_path` points at it), so
//!   tests can run in parallel. Call [`TestDb::cleanup`] to drop it.
//! - A SQLite file is shared, so all of its tables are dropped first. Run with
//!   `--test-threads 1` (ci.sh does).
#![allow(dead_code)] // Not every test binary uses every helper.

pub mod fixtures;
pub mod resend;
pub mod smtp;
pub mod sse;
pub mod whatsapp;

use std::ops::Deref;
use std::sync::atomic::{AtomicU32, Ordering};

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

pub const TEST_DATABASE_URL_ENV: &str = "MILD_TEST_DATABASE_URL";

/// The encryption key tests use (32 bytes, base64). Never a real key.
pub const TEST_ENCRYPTION_KEY: &str = "bW9jay1lbmNyeXB0aW9uLWtleS0zMi1ieXRlcyEhISE=";

/// The body cipher for tests, with [`TEST_ENCRYPTION_KEY`].
pub fn cipher() -> &'static mild_notify::BodyCipher {
    static CIPHER: std::sync::OnceLock<mild_notify::BodyCipher> = std::sync::OnceLock::new();
    CIPHER.get_or_init(|| {
        mild_notify::BodyCipher::from_env(&mild_notify::Env::from_pairs([(
            "MILD_ENCRYPTION_KEY",
            TEST_ENCRYPTION_KEY,
        )]))
        .unwrap()
    })
}

/// The same cipher, shared (for workers and servers).
pub fn cipher_arc() -> std::sync::Arc<mild_notify::BodyCipher> {
    static CIPHER: std::sync::OnceLock<std::sync::Arc<mild_notify::BodyCipher>> =
        std::sync::OnceLock::new();
    CIPHER
        .get_or_init(|| {
            std::sync::Arc::new(
                mild_notify::BodyCipher::from_env(&mild_notify::Env::from_pairs([(
                    "MILD_ENCRYPTION_KEY",
                    TEST_ENCRYPTION_KEY,
                )]))
                .unwrap(),
            )
        })
        .clone()
}

/// Stores shared settings (what `mild-notify settings set` does).
pub async fn store_settings(db: &sea_orm::DatabaseConnection, settings: &[(&str, &str)]) {
    for (key, value) in settings {
        mild_notify::settings::set(db, key, value)
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("{e}"));
    }
}
pub const DEFAULT_TEST_DATABASE_URL: &str = "sqlite::memory:";

pub fn test_database_url() -> String {
    std::env::var(TEST_DATABASE_URL_ENV)
        .ok()
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| DEFAULT_TEST_DATABASE_URL.to_owned())
}

pub struct TestDb {
    pub conn: DatabaseConnection,
    /// URL of this test database (on PostgreSQL, including the schema).
    pub url: String,
    /// The per-test schema on PostgreSQL.
    pub schema: Option<String>,
}

impl Deref for TestDb {
    type Target = DatabaseConnection;
    fn deref(&self) -> &DatabaseConnection {
        &self.conn
    }
}

impl TestDb {
    pub fn backend(&self) -> DatabaseBackend {
        self.conn.get_database_backend()
    }

    /// Drops the per-test PostgreSQL schema. A failing test skips this, which
    /// leaves its schema (`mild_test_*`) in place for inspection.
    pub async fn cleanup(self) {
        if let Some(schema) = &self.schema {
            exec(&self.conn, &format!(r#"DROP SCHEMA "{schema}" CASCADE"#)).await;
        }
        self.conn.close().await.expect("close test database");
    }

    /// Names of all tables in the test database, sorted.
    pub async fn table_names(&self) -> Vec<String> {
        let sql = match self.backend() {
            DatabaseBackend::Sqlite => {
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name"
            }
            DatabaseBackend::Postgres => {
                "SELECT table_name::text AS name FROM information_schema.tables \
                 WHERE table_schema = current_schema() ORDER BY table_name"
            }
            other => panic!("unsupported test backend {other:?}"),
        };
        query_strings(&self.conn, sql, "name").await
    }

    /// A structural description of every `notify_*` table except the
    /// migration table: columns (type, nullability, default), keys, indexes,
    /// and foreign keys. Two databases with equal fingerprints have the same
    /// schema, whatever SQL created them.
    pub async fn schema_fingerprint(&self) -> Vec<String> {
        let mut out = Vec::new();
        let tables: Vec<String> = self
            .table_names()
            .await
            .into_iter()
            .filter(|t| t.starts_with("notify_") && t != "notify_migrations")
            .collect();
        match self.backend() {
            DatabaseBackend::Sqlite => {
                for t in &tables {
                    let q = format!(
                        "SELECT 'column ' || name || ' ' || type || ' notnull=' || \"notnull\" || \
                         ' default=' || COALESCE(dflt_value, '-') || ' pk=' || pk AS line \
                         FROM pragma_table_info('{t}')"
                    );
                    out.extend(prefixed(t, query_strings(&self.conn, &q, "line").await));
                    // Automatic indexes are named after the table they were created
                    // for, so describe them by their columns, not their names.
                    let q = format!(
                        "SELECT 'index ' || CASE WHEN l.origin = 'c' THEN l.name ELSE l.origin END || \
                         ' unique=' || l.\"unique\" || ' (' || \
                         (SELECT group_concat(i.name, ',') FROM pragma_index_info(l.name) i) || ')' AS line \
                         FROM pragma_index_list('{t}') l"
                    );
                    out.extend(prefixed(t, query_strings(&self.conn, &q, "line").await));
                    let q = format!(
                        "SELECT 'fk ' || \"from\" || ' -> ' || \"table\" || '.' || \"to\" || \
                         ' on delete ' || on_delete AS line FROM pragma_foreign_key_list('{t}')"
                    );
                    out.extend(prefixed(t, query_strings(&self.conn, &q, "line").await));
                }
            }
            DatabaseBackend::Postgres => {
                let list = tables
                    .iter()
                    .map(|t| format!("'{t}'"))
                    .collect::<Vec<_>>()
                    .join(",");
                for q in [
                    format!(
                        "SELECT table_name || ': column ' || column_name || ' ' || data_type || \
                         COALESCE('(' || character_maximum_length || ')', '') || \
                         ' nullable=' || is_nullable || ' default=' || COALESCE(column_default, '-') AS line \
                         FROM information_schema.columns \
                         WHERE table_schema = current_schema() AND table_name IN ({list})"
                    ),
                    format!(
                        "SELECT table_name || ': constraint ' || constraint_name || ' ' || constraint_type AS line \
                         FROM information_schema.table_constraints \
                         WHERE table_schema = current_schema() AND table_name IN ({list}) \
                         AND constraint_type <> 'CHECK'"
                    ),
                    format!(
                        "SELECT tablename || ': index ' || indexname || ' ' || \
                         CASE WHEN indexdef LIKE 'CREATE UNIQUE %' THEN 'unique ' ELSE '' END || \
                         regexp_replace(indexdef, '^.* USING ', '') AS line \
                         FROM pg_indexes WHERE schemaname = current_schema() AND tablename IN ({list})"
                    ),
                    "SELECT c.conrelid::regclass::text || ': fk ' || c.conname || ' ' || \
                         pg_get_constraintdef(c.oid) AS line FROM pg_constraint c \
                         JOIN pg_namespace n ON n.oid = c.connamespace \
                         WHERE c.contype = 'f' AND n.nspname = current_schema()"
                        .to_string(),
                ] {
                    out.extend(query_strings(&self.conn, &q, "line").await);
                }
            }
            other => panic!("unsupported test backend {other:?}"),
        }
        out.sort();
        out
    }

    /// Names of the columns of `table`.
    pub async fn column_names(&self, table: &str) -> Vec<String> {
        let sql = match self.backend() {
            DatabaseBackend::Sqlite => format!("SELECT name FROM pragma_table_info('{table}')"),
            DatabaseBackend::Postgres => format!(
                "SELECT column_name::text AS name FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = '{table}'"
            ),
            other => panic!("unsupported test backend {other:?}"),
        };
        query_strings(&self.conn, &sql, "name").await
    }
}

/// Connects to `MILD_TEST_DATABASE_URL` and returns an empty database.
pub async fn test_db() -> TestDb {
    let url = test_database_url();

    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let schema = format!(
            "mild_test_{}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let admin = mild_notify::db::connect(&url)
            .await
            .expect("connect to test PostgreSQL");
        exec(&admin, &format!(r#"CREATE SCHEMA "{schema}""#)).await;
        admin.close().await.expect("close admin connection");

        // libpq-style `options` makes every pooled connection use the schema.
        let sep = if url.contains('?') { '&' } else { '?' };
        let scoped = format!("{url}{sep}options=-c%20search_path%3D{schema}");
        let conn = mild_notify::db::connect(&scoped)
            .await
            .expect("connect to test schema");
        return TestDb {
            conn,
            url: scoped,
            schema: Some(schema),
        };
    }

    let conn = mild_notify::db::connect(&url)
        .await
        .unwrap_or_else(|e| panic!("connect to {TEST_DATABASE_URL_ENV}={url}: {e}"));
    let db = TestDb {
        conn,
        url: url.clone(),
        schema: None,
    };
    if db.backend() == DatabaseBackend::Sqlite
        && !url.contains(":memory:")
        && !url.contains("mode=memory")
    {
        // Shared SQLite file: start from an empty database.
        exec(&db, "PRAGMA foreign_keys = OFF").await;
        for table in db.table_names().await {
            exec(&db, &format!(r#"DROP TABLE "{table}""#)).await;
        }
        exec(&db, "PRAGMA foreign_keys = ON").await;
    }
    db
}

fn prefixed(table: &str, lines: Vec<String>) -> Vec<String> {
    lines.into_iter().map(|l| format!("{table}: {l}")).collect()
}

pub async fn exec(conn: &DatabaseConnection, sql: &str) {
    conn.execute_unprepared(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

pub async fn query_strings(conn: &DatabaseConnection, sql: &str, col: &str) -> Vec<String> {
    let backend = conn.get_database_backend();
    conn.query_all(Statement::from_string(backend, sql))
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|row| row.try_get::<String>("", col).expect(col))
        .collect()
}
