//! Several mild-notify instances sharing one PostgreSQL database. Each
//! instance has its own connection pool, server and workers, like separate
//! processes. These tests need `MILD_TEST_DATABASE_URL` to be PostgreSQL
//! (ci.sh runs them there); on SQLite, which is single-instance, they return
//! early.

mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::sse::EventStream;
use common::{TestDb, test_db};
use mild_notify::inbox::{Claims, InboxAuth};
use mild_notify::migration::Migrator;
use mild_notify::server::{self, ServerConfig, Service};
use mild_notify::{Channel, Env, Notification, Templates, cors, db, send};
use reqwest::StatusCode;
use sea_orm::{DatabaseBackend, DatabaseConnection};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

const SECRET: &str = "mock-inbox-jwt-secret-0123456789abcdef";
const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const ADA: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad);
const SOON: Duration = Duration::from_secs(5);

async fn postgres_only() -> Option<TestDb> {
    let db = test_db().await;
    if db.backend() == DatabaseBackend::Postgres {
        Some(db)
    } else {
        eprintln!("skipped: several instances need PostgreSQL (set MILD_TEST_DATABASE_URL)");
        db.cleanup().await;
        None
    }
}

struct Instance {
    conn: DatabaseConnection,
    service: Service,
    url: String,
    stop: watch::Sender<bool>,
    background: Vec<tokio::task::JoinHandle<()>>,
}

impl Instance {
    /// Stops its background tasks (before the test drops the schema).
    async fn shutdown(self) {
        let _ = self.stop.send(true);
        self.service.hub.close();
        for task in self.background {
            let _ = task.await;
        }
    }
}

/// A separate instance: its own pool, server, listener and workers.
async fn instance(db: &TestDb) -> Instance {
    let conn = db::connect(&db.url).await.unwrap();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("instances");
    common::store_settings(&conn, &[("file.outbox_dir", &dir.display().to_string())]).await;
    let env = Env::from_pairs([
        ("MILD_INBOX_JWT_SECRET", SECRET),
        ("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY),
    ]);
    let config = ServerConfig::from_env(&env).unwrap();
    let service = server::build(
        &env,
        conn.clone(),
        Arc::new(Templates::load().unwrap()),
        &config,
    )
    .await
    .unwrap();
    let stop = watch::channel(false).0;
    let background = service.spawn_background(stop.subscribe());
    service.hub.ready().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, service.router.clone()).into_future());
    Instance {
        conn,
        service,
        url,
        stop,
        background,
    }
}

fn token() -> String {
    InboxAuth::from_env(&Env::from_pairs([("MILD_INBOX_JWT_SECRET", SECRET)]))
        .unwrap()
        .issue(&Claims {
            user_id: ADA,
            organization_id: ORG,
            unit_id: UNIT,
            expires_at: Utc::now() + chrono::Duration::minutes(10),
        })
}

#[tokio::test]
async fn message_delivered_by_one_instance_appears_on_a_page_connected_to_another() {
    let Some(db) = postgres_only().await else {
        return;
    };
    Migrator::up(&db.conn, None).await.unwrap();
    let (a, b) = (instance(&db).await, instance(&db).await);
    let http = reqwest::Client::new();

    // Ada's page is connected to instance B.
    let mut page = EventStream::open(&http, &b.url, &token(), None).await;
    assert_eq!(
        page.next_named("unread", SOON).await.unwrap().data,
        json!({ "count": 0 })
    );

    // Instance A's worker delivers the message.
    send(
        &a.conn,
        common::cipher(),
        Notification::new(
            ORG,
            UNIT,
            Channel::Inbox,
            "welcome",
            ADA.to_string(),
            "across",
        )
        .variables(json!({ "name": "Ada" })),
    )
    .await
    .unwrap();
    assert_eq!(a.service.workers[0].run_once().await.unwrap().sent, 1);

    let pushed = page
        .next_named("message", SOON)
        .await
        .expect("pushed across instances");
    assert_eq!(pushed.data["title"], "Welcome, Ada!");
    assert_eq!(
        page.next_named("unread", SOON).await.unwrap().data,
        json!({ "count": 1 })
    );

    // Marked read through instance A: the page on B updates too.
    let r = http
        .post(format!("{}/inbox/read-all", a.url))
        .bearer_auth(token())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        page.next_named("unread", SOON).await.unwrap().data,
        json!({ "count": 0 })
    );

    a.shutdown().await;
    b.shutdown().await;
    db.cleanup().await;
}

#[tokio::test]
async fn instances_starting_together_take_turns_migrating() {
    let Some(db) = postgres_only().await else {
        return;
    };
    // A fresh schema: four instances start at once and all migrate.
    let mut starts = Vec::new();
    for _ in 0..4 {
        let url = db.url.clone();
        starts.push(tokio::spawn(async move {
            let conn = db::connect(&url).await.unwrap();
            server::migrate(&conn).await
        }));
    }
    for start in starts {
        start.await.unwrap().expect("every instance starts");
    }
    let applied = Migrator::get_applied_migrations(&db.conn).await.unwrap();
    assert_eq!(applied.len(), Migrator::migrations().len());
    db.cleanup().await;
}

#[tokio::test]
async fn cors_origin_added_once_is_allowed_by_every_instance() {
    let Some(db) = postgres_only().await else {
        return;
    };
    Migrator::up(&db.conn, None).await.unwrap();
    let (a, b) = (instance(&db).await, instance(&db).await);
    let origin = "https://app.client.example";
    assert!(!b.service.cors.allows(origin));

    // Added through A's connection (like `mild-notify cors add`).
    cors::add(&a.conn, origin, Some(ORG), Some("client web app"))
        .await
        .unwrap()
        .unwrap();

    // B hears about it through NOTIFY, well before its 30 s reload.
    let deadline = tokio::time::Instant::now() + SOON;
    while !b.service.cors.allows(origin) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "instance B never allowed the origin"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let preflight = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{}/inbox", b.url))
        .header("origin", origin)
        .header("access-control-request-method", "GET")
        .header("access-control-request-headers", "authorization")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.headers()["access-control-allow-origin"], origin);

    cors::remove(&a.conn, origin).await.unwrap();
    let deadline = tokio::time::Instant::now() + SOON;
    while b.service.cors.allows(origin) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "instance B still allows the origin"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    a.shutdown().await;
    b.shutdown().await;
    db.cleanup().await;
}

#[tokio::test]
async fn deployments_in_separate_schemas_do_not_hear_each_other() {
    // Two schemas of one database, e.g. staging and production.
    let Some(staging) = postgres_only().await else {
        return;
    };
    let production = test_db().await;
    for db in [&staging, &production] {
        Migrator::up(&db.conn, None).await.unwrap();
    }
    let (s, p) = (instance(&staging).await, instance(&production).await);
    let http = reqwest::Client::new();
    let mut staging_page = EventStream::open(&http, &s.url, &token(), None).await;
    staging_page.next_named("unread", SOON).await.unwrap();

    // The same user id gets a message in production and reads it there.
    send(
        &p.conn,
        common::cipher(),
        Notification::new(
            ORG,
            UNIT,
            Channel::Inbox,
            "welcome",
            ADA.to_string(),
            "prod",
        )
        .variables(json!({ "name": "Ada" })),
    )
    .await
    .unwrap();
    p.service.workers[0].run_once().await.unwrap();
    http.post(format!("{}/inbox/read-all", p.url))
        .bearer_auth(token())
        .send()
        .await
        .unwrap();

    // Staging's page hears nothing of it.
    assert!(staging_page.next(Duration::from_secs(1)).await.is_none());
    s.shutdown().await;
    p.shutdown().await;
    staging.cleanup().await;
    production.cleanup().await;
}

#[tokio::test]
async fn a_changed_setting_reaches_every_instance() {
    let Some(db) = postgres_only().await else {
        return;
    };
    Migrator::up(&db.conn, None).await.unwrap();
    let (a, b) = (instance(&db).await, instance(&db).await);
    assert_eq!(b.service.pool().providers(Channel::Email), ["file"]);

    // Changed through A's connection (like `mild-notify settings set`).
    mild_notify::settings::set(&a.conn, "smtp.host", "smtp.example.test")
        .await
        .unwrap()
        .unwrap();
    mild_notify::settings::set(&a.conn, "smtp.from", "Mild <noreply@example.test>")
        .await
        .unwrap()
        .unwrap();
    mild_notify::settings::set(&a.conn, "providers.email", "smtp")
        .await
        .unwrap()
        .unwrap();

    let deadline = tokio::time::Instant::now() + SOON;
    while b.service.pool().providers(Channel::Email) != ["smtp"] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "instance B kept its providers"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    a.shutdown().await;
    b.shutdown().await;
    db.cleanup().await;
}
