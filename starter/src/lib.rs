//! A local playground for mild-notify: the real service (outbox workers,
//! providers, delivery log) with a few plain HTML pages on top.
//!
//! - Everything it writes stays in one folder (default: this crate's
//!   folder): the SQLite database `starter.db` and `outbox/`, where the file
//!   provider writes each email (`.eml`) and WhatsApp message (`.json`).
//! - Two demo users, Ada and Bob, in one demo organization and unit.
//! - Settings are mild-notify's own, stored in `starter.db`; the starter only
//!   points the file provider at its `outbox/` the first time it runs.

mod pages;
mod views;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mild_notify::inbox::{InboxAuth, InboxHub};
use mild_notify::server::{self, LiveConfig, ServerConfig};
use mild_notify::{BodyCipher, Env, Templates, WorkerConfig};
use sea_orm::DatabaseConnection;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Used for secrets that are not set, so the starter runs with no setup.
/// Public, so never for real data: the pages say when one is in use.
pub const DEV_SECRETS: [(&str, &str); 2] = [
    // 32 bytes, base64.
    (
        "MILD_ENCRYPTION_KEY",
        "c3RhcnRlci1kZXYta2V5LW5vdC1mb3ItcmVhbC11c2U=",
    ),
    (
        "MILD_INBOX_JWT_SECRET",
        "starter-development-jwt-secret-not-for-real-use",
    ),
];

/// The demo organization and unit every message belongs to.
pub const ORG: Uuid = Uuid::from_u128(0x0193_5747_0000_7000_8000_0000_0000_0001);
pub const UNIT: Uuid = Uuid::from_u128(0x0193_5747_0000_7000_8000_0000_0000_0002);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemoUser {
    /// In URLs and the "you are" cookie.
    pub key: &'static str,
    pub name: &'static str,
    pub id: Uuid,
    pub email: &'static str,
    pub phone: &'static str,
    pub time_zone: &'static str,
}

pub const USERS: [DemoUser; 2] = [
    DemoUser {
        key: "ada",
        name: "Ada",
        id: Uuid::from_u128(0x0193_5747_0000_7000_8000_0000_0000_00ad),
        email: "ada@example.com",
        phone: "+62 812-3456-7890",
        time_zone: "Asia/Jakarta",
    },
    DemoUser {
        key: "bob",
        name: "Bob",
        id: Uuid::from_u128(0x0193_5747_0000_7000_8000_0000_0000_00b0),
        email: "bob@example.com",
        phone: "+44 7700 900123",
        time_zone: "Europe/London",
    },
];

pub fn user(key: &str) -> Option<&'static DemoUser> {
    USERS.iter().find(|u| u.key == key)
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Default `127.0.0.1:3000`: only this computer can open the pages.
    pub addr: SocketAddr,
    /// Where `starter.db` and `outbox/` live.
    pub dir: PathBuf,
}

impl Config {
    /// `STARTER_ADDR` and `STARTER_DIR`, or the defaults.
    pub fn from_env() -> Result<Self, BoxError> {
        let addr = match std::env::var("STARTER_ADDR") {
            Ok(a) if !a.trim().is_empty() => a
                .trim()
                .parse()
                .map_err(|e| format!("STARTER_ADDR {a:?}: {e}"))?,
            _ => SocketAddr::from(([127, 0, 0, 1], 3000)),
        };
        let dir = match std::env::var("STARTER_DIR") {
            Ok(d) if !d.trim().is_empty() => PathBuf::from(d.trim()),
            _ => PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        };
        Ok(Self { addr, dir })
    }
}

/// What the pages share.
pub(crate) struct App {
    pub db: DatabaseConnection,
    pub cipher: Arc<BodyCipher>,
    pub templates: Arc<Templates>,
    pub live: Arc<LiveConfig>,
    pub views: views::Views,
    pub outbox_dir: PathBuf,
    pub database_file: PathBuf,
    /// Signs tokens for trying the inbox API.
    pub auth: InboxAuth,
    /// Secrets that were not set, so use [`DEV_SECRETS`].
    pub dev_secrets: Vec<&'static str>,
}

/// The starter, running.
pub struct Running {
    pub addr: SocketAddr,
    pub outbox_dir: PathBuf,
    stop: watch::Sender<bool>,
    hub: Arc<InboxHub>,
    tasks: Vec<JoinHandle<()>>,
    db: DatabaseConnection,
}

impl Running {
    /// Stops serving, lets the workers finish, closes the database.
    pub async fn shutdown(self) {
        self.hub.close();
        let _ = self.stop.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
        let _ = self.db.close().await;
    }
}

/// The process environment, with a development value for each secret in
/// [`DEV_SECRETS`] that is not set; and the names of those.
fn environment() -> (Env, Vec<&'static str>) {
    let unset = |name: &str| std::env::var(name).map_or(true, |v| v.trim().is_empty());
    let defaults: Vec<(&'static str, &'static str)> = DEV_SECRETS
        .iter()
        .copied()
        .filter(|(name, _)| unset(name))
        .collect();
    let names = defaults.iter().map(|(name, _)| *name).collect();
    let env = Env::from_fn(
        move |name| match defaults.iter().find(|(n, _)| *n == name) {
            Some((_, value)) => Some((*value).to_owned()),
            None => std::env::var(name).ok(),
        },
    );
    (env, names)
}

/// Opens (or creates) the database, migrates it, starts the workers and
/// serves the pages at `config.addr`.
pub async fn start(config: Config) -> Result<Running, BoxError> {
    std::fs::create_dir_all(&config.dir)
        .map_err(|e| format!("cannot create {}: {e}", config.dir.display()))?;
    let dir = std::fs::canonicalize(&config.dir)?;
    let database_file = dir.join("starter.db");
    let outbox_dir = dir.join("outbox");

    let (env, dev_secrets) = environment();
    if !dev_secrets.is_empty() {
        tracing::warn!(
            "not set: {}. Using the starter's public development values: fine for trying \
             things out, never for real data.",
            dev_secrets.join(", ")
        );
    }
    let db =
        mild_notify::db::connect(&format!("sqlite://{}?mode=rwc", database_file.display())).await?;
    server::migrate(&db).await?;
    // First run: the file provider writes to this folder's outbox. Later
    // changes (mild-notify settings set ...) are kept.
    let stored = mild_notify::settings::load(&db).await?;
    if !stored.contains_key("file.outbox_dir") {
        mild_notify::settings::set(&db, "file.outbox_dir", &outbox_dir.to_string_lossy())
            .await?
            .map_err(|e| format!("file.outbox_dir: {e}"))?;
    }

    let templates = Arc::new(Templates::load()?);
    let server_config = ServerConfig {
        addr: config.addr,
        workers: 1,
        migrate: false,
        worker: WorkerConfig {
            // Pages show the result almost at once.
            poll_interval: std::time::Duration::from_millis(200),
            ..WorkerConfig::default()
        },
    };
    let service = server::build(&env, db.clone(), templates.clone(), &server_config).await?;
    let outbox_dir = PathBuf::from(
        service
            .config
            .env()
            .get("MILD_FILE_OUTBOX_DIR")
            .unwrap_or_else(|| outbox_dir.to_string_lossy().into_owned()),
    );
    let app = Arc::new(App {
        db: db.clone(),
        cipher: service.cipher.clone(),
        templates,
        live: service.config.clone(),
        views: views::Views::new()?,
        outbox_dir: outbox_dir.clone(),
        database_file,
        auth: InboxAuth::from_env(&env)?,
        dev_secrets,
    });

    let (stop, stopped) = watch::channel(false);
    let mut tasks = service.spawn_background(stopped.clone());
    for worker in service.workers {
        let mut stopped = stopped.clone();
        tasks.push(tokio::spawn(async move {
            worker
                .run(async move {
                    let _ = stopped.wait_for(|s| *s).await;
                })
                .await
        }));
    }

    let router = pages::router(app).merge(service.router);
    let listener = tokio::net::TcpListener::bind(config.addr)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", config.addr))?;
    let addr = listener.local_addr()?;
    let mut stopped_server = stopped;
    tasks.push(tokio::spawn(async move {
        let served = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stopped_server.wait_for(|s| *s).await;
            })
            .await;
        if let Err(e) = served {
            tracing::error!(error = %e, "server stopped");
        }
    }));

    Ok(Running {
        addr,
        outbox_dir,
        stop,
        hub: service.hub,
        tasks,
        db,
    })
}

/// `path` relative to the working directory when it is inside it (shorter
/// to read), else as is.
pub(crate) fn display_path(path: &Path) -> String {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| path.strip_prefix(cwd).ok().map(Path::to_path_buf))
        .unwrap_or_else(|| path.to_path_buf())
        .display()
        .to_string()
}
