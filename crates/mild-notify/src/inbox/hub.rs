//! Live inbox events, from wherever a message is delivered or read to the
//! event streams that show it.
//!
//! - SQLite (one instance): events go straight to this process's streams.
//! - PostgreSQL (one or many instances): events are published with `NOTIFY`
//!   on [`INBOX_CHANNEL`], carrying ids only (NOTIFY payloads are limited to
//!   8000 bytes). Every instance runs [`listen`], which loads and renders the
//!   item and hands it to its own streams. A user connected to any instance
//!   sees messages delivered by any instance's worker.
//!
//! NOTIFY channels are database-wide, so every notice names the schema it
//! comes from (`ns`, the publisher's `current_schema()`), and listeners ignore
//! other schemas. Deployments sharing a database in separate schemas (e.g.
//! staging and production) do not hear each other.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use crate::templates::Templates;

/// PostgreSQL channel for inbox events.
pub const INBOX_CHANNEL: &str = "mild_notify_inbox";

/// Which inbox an event belongs to. A stream forwards an event only if all
/// three match its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    /// The user.
    pub user_id: Uuid,
    /// The organization.
    pub organization_id: Uuid,
    /// The unit.
    pub unit_id: Uuid,
}

impl From<super::Claims> for Scope {
    fn from(c: super::Claims) -> Self {
        Scope {
            user_id: c.user_id,
            organization_id: c.organization_id,
            unit_id: c.unit_id,
        }
    }
}

/// What open inbox streams are told.
#[derive(Debug, Clone, PartialEq)]
pub enum InboxEvent {
    /// A message arrived; `item` is the same JSON the list route returns.
    New {
        /// Whose streams get it.
        scope: Scope,
        /// The item.
        item: Value,
    },
    /// Some messages were marked read (the unread count changed).
    Read {
        /// Whose streams get the new count.
        scope: Scope,
    },
    /// Events may have been missed (the listener reconnected): every stream
    /// tells its page to refetch.
    Resync,
}

impl InboxEvent {
    /// `None` for events addressed to every stream.
    pub fn scope(&self) -> Option<Scope> {
        match self {
            InboxEvent::New { scope, .. } | InboxEvent::Read { scope } => Some(*scope),
            InboxEvent::Resync => None,
        }
    }
}

/// Fans inbox events out to event streams; see the module docs.
pub struct InboxHub {
    events: broadcast::Sender<InboxEvent>,
    shutdown: watch::Sender<bool>,
    /// Set on PostgreSQL: publish through NOTIFY.
    postgres: Option<DatabaseConnection>,
    listening: watch::Sender<bool>,
}

impl InboxHub {
    /// Events buffered per slow stream before it is told to resync.
    pub const CAPACITY: usize = 1024;

    /// Events stay in this process (SQLite, tests).
    pub fn new() -> Arc<Self> {
        Self::build(None)
    }

    /// Events go through PostgreSQL NOTIFY on `db` if it is PostgreSQL, so
    /// every instance's streams get them. Run [`listen`] alongside.
    pub fn for_database(db: &DatabaseConnection) -> Arc<Self> {
        Self::build((db.get_database_backend() == DatabaseBackend::Postgres).then(|| db.clone()))
    }

    fn build(postgres: Option<DatabaseConnection>) -> Arc<Self> {
        Arc::new(Self {
            events: broadcast::channel(Self::CAPACITY).0,
            shutdown: watch::channel(false).0,
            listening: watch::channel(postgres.is_none()).0,
            postgres,
        })
    }

    /// Whether events go through PostgreSQL to every instance.
    pub fn is_distributed(&self) -> bool {
        self.postgres.is_some()
    }

    /// Sends `event` to the streams it concerns, on every instance when distributed.
    pub async fn publish(&self, event: InboxEvent) {
        let Some(db) = &self.postgres else {
            self.local(event);
            return;
        };
        let payload = match &event {
            InboxEvent::New { scope, item } => json!({
                "kind": "new", "id": item["id"],
                "user": scope.user_id, "org": scope.organization_id, "unit": scope.unit_id,
            }),
            InboxEvent::Read { scope } => json!({
                "kind": "read",
                "user": scope.user_id, "org": scope.organization_id, "unit": scope.unit_id,
            }),
            InboxEvent::Resync => json!({ "kind": "resync" }),
        };
        let notify = db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT pg_notify($1, ($2::jsonb || jsonb_build_object('ns', current_schema()))::text)",
                [INBOX_CHANNEL.into(), payload.to_string().into()],
            ))
            .await;
        if let Err(e) = notify {
            // At least this instance's streams get it.
            tracing::warn!(error = %e, "cannot NOTIFY an inbox event; delivering locally only");
            self.local(event);
        }
    }

    /// To this process's streams only.
    pub(crate) fn local(&self, event: InboxEvent) {
        // No open streams is fine.
        let _ = self.events.send(event);
    }

    /// A receiver of every event for this process's streams.
    pub fn subscribe(&self) -> broadcast::Receiver<InboxEvent> {
        self.events.subscribe()
    }

    pub(crate) fn has_streams(&self) -> bool {
        self.events.receiver_count() > 0
    }

    /// Ends every open stream (on shutdown, so the server can stop).
    pub fn close(&self) {
        let _ = self.shutdown.send(true);
    }

    pub(crate) fn closed(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Resolves once events from other instances arrive: right away on
    /// SQLite, once [`listen`] is subscribed on PostgreSQL.
    pub async fn ready(&self) {
        let mut listening = self.listening.subscribe();
        let _ = listening.wait_for(|l| *l).await;
    }
}

/// Reloads shared configuration (settings, CORS origins) when told it changed.
pub trait ConfigReload: Send + Sync {
    /// Reloads now.
    fn reload(&self) -> futures_util::future::BoxFuture<'_, ()>;
}

/// On PostgreSQL: receives inbox events ([`INBOX_CHANNEL`]) for this
/// instance's streams, and configuration changes
/// ([`crate::cors::CONFIG_CHANNEL`]), until `stop`. Reconnects on its own;
/// after a reconnect every stream is told to resync, because notices sent
/// meanwhile are lost. Does nothing on SQLite.
pub async fn listen(
    hub: Arc<InboxHub>,
    templates: Arc<Templates>,
    cipher: Arc<crate::crypto::BodyCipher>,
    config: Arc<dyn ConfigReload>,
    mut stop: watch::Receiver<bool>,
) {
    let Some(db) = hub.postgres.clone() else {
        return;
    };
    let pool = db.get_postgres_connection_pool();
    // Notices name their schema; this is ours.
    let schema = loop {
        match current_schema(&db).await {
            Ok(s) => break s,
            Err(e) => {
                tracing::warn!(error = %e, "inbox listener cannot read current_schema(); retrying");
                tokio::select! {
                    _ = stop.wait_for(|s| *s) => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    };
    loop {
        let mut listener = match sea_orm::sqlx::postgres::PgListener::connect_with(pool).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "inbox listener cannot connect; retrying");
                tokio::select! {
                    _ = stop.wait_for(|s| *s) => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            }
        };
        if let Err(e) = listener
            .listen_all([INBOX_CHANNEL, crate::cors::CONFIG_CHANNEL])
            .await
        {
            tracing::warn!(error = %e, "inbox listener cannot LISTEN; retrying");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        // Anything sent while we were not listening is lost: streams opened
        // before now refetch. Then mark ready, so a stream opened after
        // `ready()` does not get this resync.
        hub.local(InboxEvent::Resync);
        config.reload().await;
        let _ = hub.listening.send(true);

        loop {
            let notification = tokio::select! {
                _ = stop.wait_for(|s| *s) => return,
                n = listener.try_recv() => n,
            };
            match notification {
                Ok(Some(n)) if n.channel() == crate::cors::CONFIG_CHANNEL => {
                    if n.payload() != schema {
                        continue; // another schema's configuration
                    }
                    config.reload().await;
                }
                Ok(Some(n)) => {
                    if let Err(e) =
                        forward(&hub, &db, &templates, &cipher, &schema, n.payload()).await
                    {
                        tracing::warn!(error = %e, "cannot forward an inbox event");
                    }
                }
                // Connection lost; the next try_recv reconnects.
                Ok(None) => {
                    tracing::warn!("inbox listener reconnecting");
                    hub.local(InboxEvent::Resync);
                    config.reload().await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "inbox listener failed; reconnecting");
                    let _ = hub.listening.send(false);
                    break;
                }
            }
        }
    }
}

async fn current_schema(db: &DatabaseConnection) -> Result<String, sea_orm::DbErr> {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT current_schema()::text AS schema",
        ))
        .await?
        .ok_or_else(|| sea_orm::DbErr::Custom("current_schema() returned nothing".into()))?;
    row.try_get("", "schema")
}

async fn forward(
    hub: &InboxHub,
    db: &DatabaseConnection,
    templates: &Templates,
    cipher: &crate::crypto::BodyCipher,
    schema: &str,
    payload: &str,
) -> Result<(), String> {
    let v: Value = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    if v.get("ns").and_then(Value::as_str) != Some(schema) {
        return Ok(()); // another schema's inbox
    }
    let uuid = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| format!("bad {k} in {payload}"))
    };
    match v.get("kind").and_then(Value::as_str) {
        Some("new") => {
            // Loading costs a query; skip it when nobody here is listening.
            if !hub.has_streams() {
                return Ok(());
            }
            if let Some((scope, item)) = super::store::item(db, templates, cipher, uuid("id")?)
                .await
                .map_err(|e| e.to_string())?
            {
                hub.local(InboxEvent::New { scope, item });
            }
        }
        Some("read") => hub.local(InboxEvent::Read {
            scope: Scope {
                user_id: uuid("user")?,
                organization_id: uuid("org")?,
                unit_id: uuid("unit")?,
            },
        }),
        Some("resync") => hub.local(InboxEvent::Resync),
        other => return Err(format!("unknown inbox event {other:?}")),
    }
    Ok(())
}
