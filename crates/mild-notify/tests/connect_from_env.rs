//! `connect_from_env()` falls back to SQLite in `./mild_notify.db`.
//!
//! The only test in this binary, because it changes the process environment
//! and working directory.

use std::io::Write;
use std::sync::{Arc, Mutex};

use mild_notify::db::{self, FALLBACK_SQLITE_FILE};
use sea_orm::{ConnectionTrait, DatabaseBackend};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn take_lines(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.0.lock().unwrap());
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[tokio::test]
async fn uses_sqlite_file_when_database_url_is_unset_or_empty() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("connect-from-env");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let file = dir.join(FALLBACK_SQLITE_FILE);

    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::TRACE)
        .finish();
    // current_thread runtime: the whole test runs on this thread.
    let _guard = tracing::subscriber::set_default(subscriber);

    for value in [None, Some(""), Some("   ")] {
        // SAFETY: this binary has a single test and nothing else reads or
        // writes the environment concurrently.
        unsafe {
            match value {
                None => std::env::remove_var(db::DATABASE_URL_ENV),
                Some(v) => std::env::set_var(db::DATABASE_URL_ENV, v),
            }
        }
        let _ = std::fs::remove_file(&file);

        let conn = db::connect_from_env().await.unwrap();

        assert_eq!(
            conn.get_database_backend(),
            DatabaseBackend::Sqlite,
            "DATABASE_URL={value:?}"
        );
        assert!(
            file.exists(),
            "{} was not created (DATABASE_URL={value:?})",
            file.display()
        );
        conn.execute_unprepared("CREATE TABLE probe (id INTEGER)")
            .await
            .unwrap();
        conn.close().await.unwrap();

        let warns: Vec<_> = logs
            .take_lines()
            .into_iter()
            .filter(|l| l.contains("WARN"))
            .collect();
        assert_eq!(warns.len(), 1, "expected one warn line, got {warns:#?}");
        assert!(
            warns[0].contains(&file.display().to_string()),
            "warn line does not name {}: {}",
            file.display(),
            warns[0]
        );
    }
}
