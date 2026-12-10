//! Database connections for PostgreSQL and SQLite.

use std::time::Duration;

use sea_orm::sqlx::sqlite::SqliteJournalMode;
use sea_orm::{ConnectOptions, Database, DatabaseConnection, DbErr};

/// Environment variable holding the database URL used by [`connect_from_env`].
pub const DATABASE_URL_ENV: &str = "DATABASE_URL";

/// SQLite file used by [`connect_from_env`] when `DATABASE_URL` is unset or empty.
/// Relative to the current working directory.
pub const FALLBACK_SQLITE_FILE: &str = "mild_notify.db";

/// How long a SQLite connection waits for a lock before failing with `SQLITE_BUSY`.
pub const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Connects to `url`, which can be `postgres://…`, `postgresql://…` or `sqlite:…`.
///
/// Every SQLite connection in the pool gets WAL journaling, a 5 second busy
/// timeout and enforced foreign keys. For in-memory databases SQLite keeps
/// its `memory` journal, since WAL needs a file.
pub async fn connect(url: &str) -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new(url);
    // sea-orm logs every SQL statement at INFO by default; keep that for debugging only.
    options.sqlx_logging_level(log::LevelFilter::Debug);
    options.map_sqlx_sqlite_opts(|sqlite| {
        sqlite
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .foreign_keys(true)
    });
    Database::connect(options).await
}

/// Connects to `DATABASE_URL` (PostgreSQL in production) when it is set and not
/// empty.
///
/// Otherwise falls back to SQLite in `./mild_notify.db`, creates the file if it
/// is missing, and logs one `warn` line naming the file.
pub async fn connect_from_env() -> Result<DatabaseConnection, DbErr> {
    match std::env::var(DATABASE_URL_ENV) {
        Ok(url) if !url.trim().is_empty() => connect(url.trim()).await,
        _ => {
            let path = std::env::current_dir()
                .map(|dir| dir.join(FALLBACK_SQLITE_FILE))
                .unwrap_or_else(|_| FALLBACK_SQLITE_FILE.into());
            tracing::warn!(
                file = %path.display(),
                "{DATABASE_URL_ENV} is not set, falling back to SQLite file {}",
                path.display()
            );
            // mode=rwc: read, write, and create the file if it is missing.
            connect(&format!("sqlite:{FALLBACK_SQLITE_FILE}?mode=rwc")).await
        }
    }
}
