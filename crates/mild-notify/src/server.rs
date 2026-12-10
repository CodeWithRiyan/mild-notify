//! The `mild-notify` service: the HTTP API and the outbox workers in one
//! process.
//!
//! The process environment holds secrets and per-instance values:
//!
//! | variable | |
//! |---|---|
//! | `DATABASE_URL` | PostgreSQL; unset: SQLite `./mild_notify.db` (see [`crate::db`]) |
//! | `MILD_HTTP_ADDR` | listen address, default `0.0.0.0:8080` |
//! | `MILD_WORKERS` | outbox workers, default 1 |
//! | `MILD_WORKER_POLL_SECS` | idle poll interval, default 1 |
//! | `MILD_MIGRATE` | run pending migrations at startup, default `true` |
//! | `MILD_ENCRYPTION_KEY` (+ `_OLD_KEYS`) | message body encryption, required ([`crate::crypto`]) |
//! | `MILD_INBOX_JWT_SECRET` | enables `/inbox/*` and `/preferences` ([`crate::inbox`]) |
//! | `WHATSAPP_APP_SECRET`, `WHATSAPP_WEBHOOK_VERIFY_TOKEN` | enable `/webhooks/whatsapp` |
//! | `RESEND_WEBHOOK_SECRET[_DELIVERY,_BOUNCE,_COMPLAINT]` | enable `/webhooks/resend/*` |
//! | provider secrets | `RESEND_API_KEY`, `SMTP_USERNAME`/`SMTP_PASSWORD`, `WHATSAPP_ACCESS_TOKEN` |
//!
//! Everything shared by every instance (provider order, senders, timeouts,
//! retention) is in the database: see [`crate::settings`].
//!
//! Routes: `GET /healthz`, the inbox and preferences API (with CORS for the
//! origins in `notify_cors_origins`), the WhatsApp and Resend webhooks.
//!
//! Several instances can share one PostgreSQL database: workers claim outbox
//! rows with leases, live inbox events and configuration changes travel over
//! `LISTEN/NOTIFY`, startup migrations take an advisory lock. With SQLite,
//! run a single instance.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use sea_orm::DatabaseConnection;
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use tokio::sync::watch;

use crate::cors::CorsOrigins;
use crate::crypto::BodyCipher;
use crate::entity::Channel;
use crate::inbox::{self, InboxAuth, InboxHub, InboxProvider, InboxState};
use crate::migration::Migrator;
use crate::provider::{ConfigError, Env, ProviderPool, SharedPool};
use crate::settings;
use crate::templates::Templates;
use crate::webhook::{resend, whatsapp};
use crate::worker::{Worker, WorkerConfig};

/// Any error, for startup.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Per-instance settings of the service, from the environment.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// `MILD_HTTP_ADDR`, default `0.0.0.0:8080`.
    pub addr: SocketAddr,
    /// `MILD_WORKERS`, default 1.
    pub workers: usize,
    /// `MILD_MIGRATE`: run pending migrations at startup, default true.
    pub migrate: bool,
    /// Worker settings (`MILD_WORKER_POLL_SECS` for the poll interval).
    pub worker: WorkerConfig,
}

impl ServerConfig {
    /// Reads the variables above.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let addr = env
            .parsed::<SocketAddr>("MILD_HTTP_ADDR")?
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 8080)));
        let migrate = match env.get("MILD_MIGRATE").as_deref() {
            None | Some("true" | "1" | "yes") => true,
            Some("false" | "0" | "no") => false,
            Some(other) => {
                return Err(ConfigError::Invalid {
                    var: "MILD_MIGRATE",
                    message: format!("{other:?}: expected true or false"),
                });
            }
        };
        let worker = WorkerConfig {
            poll_interval: env.seconds("MILD_WORKER_POLL_SECS", Duration::from_secs(1))?,
            ..WorkerConfig::default()
        };
        Ok(Self {
            addr,
            workers: env.parsed::<usize>("MILD_WORKERS")?.unwrap_or(1).max(1),
            migrate,
            worker,
        })
    }
}

/// The assembled service, not yet running.
pub struct Service {
    /// The HTTP routes: health check, inbox API (if its secret is set), webhooks (if theirs are).
    pub router: Router,
    /// The outbox workers (`MILD_WORKERS`), not started yet: run each with [`Worker::run`].
    pub workers: Vec<Worker>,
    /// Live inbox events; close it on shutdown so open streams end.
    pub hub: Arc<InboxHub>,
    /// The allowed browser origins.
    pub cors: Arc<CorsOrigins>,
    /// Settings and providers as this instance knows them now.
    pub config: Arc<LiveConfig>,
    /// The body cipher.
    pub cipher: Arc<BodyCipher>,
    templates: Arc<Templates>,
}

impl Service {
    /// The provider pool in use now (it is rebuilt when settings change).
    pub fn pool(&self) -> Arc<ProviderPool> {
        self.config.pool.current()
    }

    /// Starts what runs beside the HTTP server until `stop`: the listener
    /// (PostgreSQL: inbox events and configuration changes), the periodic
    /// configuration reload, and the hourly body encryption and retention.
    pub fn spawn_background(
        &self,
        stop: watch::Receiver<bool>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let listener = tokio::spawn(inbox::listen(
            self.hub.clone(),
            self.templates.clone(),
            self.cipher.clone(),
            self.config.clone(),
            stop.clone(),
        ));
        let (config, mut stop_reload) = (self.config.clone(), stop.clone());
        let reload = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_reload.wait_for(|s| *s) => return,
                    _ = tokio::time::sleep(crate::cors::REFRESH) => {}
                }
                config.reload_now().await;
            }
        });
        let (config, cipher, mut stop_retention) = (self.config.clone(), self.cipher.clone(), stop);
        let retention = tokio::spawn(async move {
            loop {
                config.housekeeping(&cipher).await;
                tokio::select! {
                    _ = stop_retention.wait_for(|s| *s) => return,
                    _ = tokio::time::sleep(crate::retention::INTERVAL) => {}
                }
            }
        });
        vec![listener, reload, retention]
    }
}

/// Configuration shared by every instance (settings, CORS origins), as this
/// instance knows it now. Reloaded when another instance announces a change
/// and every 30 seconds.
pub struct LiveConfig {
    db: DatabaseConnection,
    process: Env,
    hub: Arc<InboxHub>,
    cors: Arc<CorsOrigins>,
    /// The providers in use; replaced when the provider settings change.
    pub pool: SharedPool,
    settings: std::sync::RwLock<HashMap<String, String>>,
}

impl LiveConfig {
    /// The settings (database) layered over secrets and per-instance values
    /// (process environment).
    pub fn env(&self) -> Env {
        settings::layered(self.settings.read().unwrap().clone(), self.process.clone())
    }

    /// `retention.days`, or the default.
    pub fn retention_days(&self) -> u32 {
        self.env()
            .parsed::<u32>("MILD_RETENTION_DAYS")
            .ok()
            .flatten()
            .unwrap_or(crate::retention::DEFAULT_DAYS)
    }

    fn build_pool(&self, env: &Env) -> Result<ProviderPool, BoxError> {
        Ok(ProviderPool::from_env(env)?.add(
            Channel::Inbox,
            1,
            Arc::new(InboxProvider::new(self.db.clone(), self.hub.clone())),
        )?)
    }

    /// Reloads CORS origins and settings; rebuilds the provider pool if the
    /// settings changed. A pool that cannot be built (say a provider's secret
    /// is missing) is refused and the current one kept.
    pub async fn reload_now(&self) {
        if let Err(e) = self.cors.refresh(&self.db).await {
            tracing::warn!(error = %e, "cannot reload CORS origins");
        }
        let stored = match settings::load(&self.db).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "cannot reload settings");
                return;
            }
        };
        if *self.settings.read().unwrap() == stored {
            return;
        }
        let env = settings::layered(stored.clone(), self.process.clone());
        match self.build_pool(&env) {
            Ok(pool) => {
                self.pool.replace(Arc::new(pool));
                *self.settings.write().unwrap() = stored;
                tracing::info!(
                    email = ?self.pool.current().providers(Channel::Email),
                    whatsapp = ?self.pool.current().providers(Channel::WhatsApp),
                    "settings changed, providers rebuilt"
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "new settings rejected, keeping the current providers")
            }
        }
    }

    /// Encrypts bodies left in plaintext, fills missing recipient hashes,
    /// then applies retention.
    pub async fn housekeeping(&self, cipher: &BodyCipher) {
        match crate::crypto::encrypt_plaintext_bodies(&self.db, cipher).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                encrypted = n,
                "encrypted message bodies stored in plaintext"
            ),
            Err(e) => tracing::warn!(error = %e, "cannot encrypt plaintext bodies"),
        }
        match crate::crypto::backfill_recipient_hashes(&self.db, cipher).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(hashed = n, "filled in recipient hashes"),
            Err(e) => tracing::warn!(error = %e, "cannot fill in recipient hashes"),
        }
        if let Err(e) =
            crate::retention::run(&self.db, cipher, self.retention_days(), chrono::Utc::now()).await
        {
            tracing::warn!(error = %e, "retention failed");
        }
    }
}

impl inbox::ConfigReload for LiveConfig {
    fn reload(&self) -> futures_util::future::BoxFuture<'_, ()> {
        Box::pin(self.reload_now())
    }
}

/// Runs pending migrations. On PostgreSQL they run in one transaction
/// holding an advisory lock, so instances starting together take turns
/// instead of racing.
pub async fn migrate(db: &DatabaseConnection) -> Result<(), sea_orm::DbErr> {
    use sea_orm::{ConnectionTrait, DatabaseBackend, TransactionTrait};
    if db.get_database_backend() != DatabaseBackend::Postgres {
        return Migrator::up(db, None).await;
    }
    let txn = db.begin().await?;
    // Any fixed number; it only has to be the same for every instance.
    txn.execute_unprepared("SELECT pg_advisory_xact_lock(7716281735001)")
        .await?;
    Migrator::up(&txn, None).await?;
    txn.commit().await
}

/// Builds routes and workers. `env` is the process environment: secrets and
/// per-instance values. Shared settings come from the database (see
/// [`crate::settings`]). Optional parts (the inbox API, the webhooks) are
/// mounted only when their secrets are set.
pub async fn build(
    env: &Env,
    db: DatabaseConnection,
    templates: Arc<Templates>,
    config: &ServerConfig,
) -> Result<Service, BoxError> {
    let cipher = Arc::new(BodyCipher::from_env(env)?);
    let hub = InboxHub::for_database(&db);
    let cors = CorsOrigins::load(&db).await?;
    let stored = settings::load(&db).await?;
    let live = LiveConfig {
        db: db.clone(),
        process: env.clone(),
        hub: hub.clone(),
        cors: cors.clone(),
        // Replaced right below, once the settings are known.
        pool: SharedPool::new(Arc::new(ProviderPool::new(Default::default()))),
        settings: std::sync::RwLock::new(stored.clone()),
    };
    let layered = settings::layered(stored, env.clone());
    live.pool.replace(Arc::new(live.build_pool(&layered)?));
    let live = Arc::new(live);

    let mut router = Router::new()
        .route("/healthz", get(health))
        .with_state(db.clone());

    if env.get("MILD_INBOX_JWT_SECRET").is_some() {
        router = router.merge(
            inbox::router(InboxState {
                db: db.clone(),
                templates: templates.clone(),
                cipher: cipher.clone(),
                hub: hub.clone(),
                auth: Arc::new(InboxAuth::from_env(env)?),
            })
            .layer(cors.layer()),
        );
        tracing::info!("inbox API enabled at /inbox and /preferences");
    } else {
        tracing::warn!("MILD_INBOX_JWT_SECRET is not set: the inbox API is disabled");
    }
    if env.get("WHATSAPP_APP_SECRET").is_some() {
        router = router.merge(whatsapp::router(
            db.clone(),
            whatsapp::WebhookConfig::from_env(env)?,
        ));
        tracing::info!(path = whatsapp::PATH, "WhatsApp status webhook enabled");
    }
    let resend_webhooks = resend::WebhookConfig::from_env(env)?;
    if !resend_webhooks.is_empty() {
        router = router.merge(resend::router(db.clone(), resend_webhooks));
        tracing::info!("Resend webhooks enabled at /webhooks/resend/*");
    }

    let workers = (0..config.workers)
        .map(|_| {
            Worker::with_shared_pool(
                db.clone(),
                templates.clone(),
                cipher.clone(),
                live.pool.clone(),
            )
            .with_config(config.worker.clone())
        })
        .collect();
    Ok(Service {
        router,
        workers,
        hub,
        cors,
        config: live,
        cipher,
        templates,
    })
}

async fn health(State(db): State<DatabaseConnection>) -> impl IntoResponse {
    match db.ping().await {
        Ok(()) => (StatusCode::OK, Json(json!({ "status": "ok" }))),
        Err(e) => {
            tracing::warn!(error = %e, "health check: database unreachable");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "database unreachable" })),
            )
        }
    }
}

/// Runs the service until SIGTERM or Ctrl-C.
pub async fn run(env: Env) -> Result<(), BoxError> {
    let config = ServerConfig::from_env(&env)?;
    for (var, key) in settings::misplaced_in(&env) {
        tracing::warn!(
            "{var} is set in the environment but is a shared setting now, stored in the \
             database; it is ignored. Move it: mild-notify settings set {key} <value>"
        );
    }
    // A broken template stops startup here, before anything is served or sent.
    let templates = Arc::new(Templates::load()?);
    let db = crate::db::connect_from_env().await?;
    if config.migrate {
        migrate(&db).await?;
    }
    let service = build(&env, db.clone(), templates, &config).await?;
    tracing::info!(
        addr = %config.addr,
        workers = config.workers,
        email = ?service.pool().providers(Channel::Email),
        whatsapp = ?service.pool().providers(Channel::WhatsApp),
        "mild-notify starting"
    );

    let (stop, stopped) = watch::channel(false);
    let background = service.spawn_background(stopped.clone());
    let worker_tasks: Vec<_> = service
        .workers
        .into_iter()
        .map(|worker| {
            let mut stopped = stopped.clone();
            tokio::spawn(async move {
                worker
                    .run(async move {
                        let _ = stopped.wait_for(|s| *s).await;
                    })
                    .await
            })
        })
        .collect();

    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    let hub = service.hub.clone();
    axum::serve(listener, service.router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("shutting down");
            // Live streams never end on their own; close them so the
            // server can stop.
            hub.close();
            let _ = stop.send(true);
        })
        .await?;
    for task in worker_tasks.into_iter().chain(background) {
        let _ = task.await;
    }
    db.close().await?;
    tracing::info!("stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
