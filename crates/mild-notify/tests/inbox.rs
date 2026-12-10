//! The in-app inbox through the real server assembly (`server::build`),
//! over HTTP, on the database in `MILD_TEST_DATABASE_URL`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::sse::EventStream;
use common::{TestDb, test_db};
use mild_notify::entity::inbox;
use mild_notify::inbox::{Claims, InboxAuth, InboxHub, InboxProvider};
use mild_notify::migration::Migrator;
use mild_notify::server::{self, ServerConfig, Service};
use mild_notify::{Channel, Env, Error, Notification, OutgoingMessage, Provider, Templates, send};
use reqwest::StatusCode;
use sea_orm::{EntityTrait, PaginatorTrait, TransactionTrait};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

const SECRET: &str = "mock-inbox-jwt-secret-0123456789abcdef";
const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const OTHER_ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0009);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const OTHER_UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0003);
const ADA: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad);
const BOB: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00b0);

struct Setup {
    db: TestDb,
    service: Service,
    url: String,
    http: reqwest::Client,
    auth: InboxAuth,
    stop: watch::Sender<bool>,
    background: Vec<tokio::task::JoinHandle<()>>,
}

fn env() -> Env {
    Env::from_pairs([
        ("MILD_INBOX_JWT_SECRET", SECRET),
        ("MILD_WORKER_POLL_SECS", "0.02"),
        ("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY),
    ])
}

async fn setup() -> Setup {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("inbox-tests")
        .join(Uuid::now_v7().to_string());
    common::store_settings(&db.conn, &[("file.outbox_dir", &dir.display().to_string())]).await;
    let env = env();
    let config = ServerConfig::from_env(&env).unwrap();
    let templates = Arc::new(Templates::load().unwrap());
    let service = server::build(&env, db.conn.clone(), templates, &config)
        .await
        .unwrap();
    let stop = watch::channel(false).0;
    let background = service.spawn_background(stop.subscribe());
    // On PostgreSQL live events travel through LISTEN/NOTIFY: wait for it.
    service.hub.ready().await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, service.router.clone()).into_future());
    Setup {
        db,
        service,
        url,
        http: reqwest::Client::new(),
        auth: InboxAuth::from_env(&env).unwrap(),
        stop,
        background,
    }
}

impl Setup {
    fn token(&self, user: Uuid, org: Uuid, unit: Uuid) -> String {
        self.auth.issue(&Claims {
            user_id: user,
            organization_id: org,
            unit_id: unit,
            expires_at: Utc::now() + chrono::Duration::minutes(10),
        })
    }

    /// Starts the server's outbox workers in the background, as `run` does.
    fn start_workers(&mut self) {
        for worker in std::mem::take(&mut self.service.workers) {
            let mut stopped = self.stop.subscribe();
            tokio::spawn(async move {
                worker
                    .run(async move {
                        let _ = stopped.wait_for(|s| *s).await;
                    })
                    .await
            });
        }
    }

    async fn deliver_all(&self) {
        let stats = self.service.workers[0].run_once().await.unwrap();
        assert_eq!(stats.claimed, stats.sent, "{stats:?}");
    }

    async fn get(&self, path: &str, token: &str) -> (StatusCode, Value) {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = r.status();
        (
            status,
            serde_json::from_str(&r.text().await.unwrap()).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, path: &str, token: &str) -> (StatusCode, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.url))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = r.status();
        (
            status,
            serde_json::from_str(&r.text().await.unwrap()).unwrap_or(Value::Null),
        )
    }

    async fn cleanup(self) {
        let _ = self.stop.send(true);
        self.service.hub.close();
        // Let the background tasks finish before their schema goes away.
        for task in self.background {
            let _ = task.await;
        }
        self.db.cleanup().await;
    }
}

fn welcome(user: Uuid, org: Uuid, unit: Uuid, key: &str) -> Notification {
    Notification::new(org, unit, Channel::Inbox, "welcome", user.to_string(), key)
        .variables(json!({ "name": "Ada" }))
}

fn order(user: Uuid, key: &str, number: &str) -> Notification {
    Notification::new(
        ORG,
        UNIT,
        Channel::Inbox,
        "order_shipped",
        user.to_string(),
        key,
    )
    .locale("id-ID")
    .variables(json!({
        "name": "Ada",
        "order_number": number,
        "tracking_url": format!("https://example.com/t/{number}"),
    }))
}

const SOON: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(800);

// ---- done: a new message appears without a reload ------------------------------------

#[tokio::test]
async fn new_message_appears_on_the_open_stream_without_reload() {
    let mut s = setup().await;
    s.start_workers();

    // Ada's page is open. So are Ada's page in another unit, and Bob's.
    let mut ada = EventStream::open(&s.http, &s.url, &s.token(ADA, ORG, UNIT), None).await;
    let mut ada_other_unit =
        EventStream::open(&s.http, &s.url, &s.token(ADA, ORG, OTHER_UNIT), None).await;
    let mut bob = EventStream::open(&s.http, &s.url, &s.token(BOB, ORG, UNIT), None).await;
    for stream in [&mut ada, &mut ada_other_unit, &mut bob] {
        let first = stream.next(SOON).await.expect("unread count on connect");
        assert_eq!(
            (first.event.as_str(), &first.data),
            ("unread", &json!({ "count": 0 }))
        );
    }

    // The application sends Ada a message (committed transaction); the
    // worker delivers it; it is pushed to Ada's open page.
    let tx = s.db.begin().await.unwrap();
    let message_id = send(
        &tx,
        common::cipher(),
        welcome(ADA, ORG, UNIT, "welcome-ada"),
    )
    .await
    .unwrap()
    .message_id();
    tx.commit().await.unwrap();

    let pushed = ada
        .next_named("message", SOON)
        .await
        .expect("pushed without a reload");
    assert_eq!(pushed.data["title"], "Welcome, Ada!");
    assert_eq!(
        pushed.data["body"],
        "Your account is ready. Take a look around."
    );
    assert_eq!(pushed.data["type"], "welcome");
    assert_eq!(pushed.data["message_id"], message_id.to_string());
    assert_eq!(pushed.data["read_at"], Value::Null);
    assert_eq!(pushed.id.as_deref(), pushed.data["id"].as_str());
    let count = ada.next_named("unread", SOON).await.unwrap();
    assert_eq!(count.data, json!({ "count": 1 }));

    // Nobody else sees it: not Bob, not Ada in another unit.
    assert!(bob.next_named("message", QUIET).await.is_none());
    assert!(ada_other_unit.next_named("message", QUIET).await.is_none());

    // The same push for Ada's other unit goes only to that page.
    send(
        &s.db.conn,
        common::cipher(),
        welcome(ADA, ORG, OTHER_UNIT, "welcome-ada-2"),
    )
    .await
    .unwrap();
    let other = ada_other_unit
        .next_named("message", SOON)
        .await
        .expect("pushed");
    assert_eq!(other.data["title"], "Welcome, Ada!");
    assert!(ada.next_named("message", QUIET).await.is_none());

    // And the list (what a reload would show) agrees with what was pushed.
    let (_, list) = s.get("/inbox", &s.token(ADA, ORG, UNIT)).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0], pushed.data);

    s.cleanup().await;
}

#[tokio::test]
async fn rolled_back_message_never_reaches_the_inbox() {
    let mut s = setup().await;
    s.start_workers();
    let mut ada = EventStream::open(&s.http, &s.url, &s.token(ADA, ORG, UNIT), None).await;
    ada.next_named("unread", SOON).await.unwrap();

    let tx = s.db.begin().await.unwrap();
    send(
        &tx,
        common::cipher(),
        welcome(ADA, ORG, UNIT, "rolled-back"),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    assert!(ada.next_named("message", QUIET).await.is_none());
    let (_, count) = s.get("/inbox/unread-count", &s.token(ADA, ORG, UNIT)).await;
    assert_eq!(count, json!({ "unread": 0 }));
    s.cleanup().await;
}

// ---- list, count, mark read ------------------------------------------------------------

#[tokio::test]
async fn list_count_and_mark_read() {
    let s = setup().await;
    for (i, number) in ["INV-1", "INV-2", "INV-3"].iter().enumerate() {
        send(
            &s.db.conn,
            common::cipher(),
            order(ADA, &format!("order-{i}"), number),
        )
        .await
        .unwrap();
        s.deliver_all().await;
    }
    let ada = s.token(ADA, ORG, UNIT);

    // Newest first, rendered in the message's locale.
    let (status, list) = s.get("/inbox", &ada).await;
    assert_eq!(status, StatusCode::OK);
    let titles: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        [
            "Pesanan INV-3 telah dikirim",
            "Pesanan INV-2 telah dikirim",
            "Pesanan INV-1 telah dikirim"
        ]
    );
    assert_eq!(
        list["items"][0]["variables"]["tracking_url"],
        "https://example.com/t/INV-3"
    );
    let ids: Vec<String> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();

    // Paging.
    let (_, page) = s.get("/inbox?limit=2", &ada).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["next_before"], ids[1]);
    let (_, rest) = s
        .get(&format!("/inbox?limit=2&before={}", ids[1]), &ada)
        .await;
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert_eq!(rest["items"][0]["id"], ids[2]);

    assert_eq!(
        s.get("/inbox/unread-count", &ada).await.1,
        json!({ "unread": 3 })
    );

    // Mark one read; again keeps the first time.
    let (status, first) = s.post(&format!("/inbox/{}/read", ids[0]), &ada).await;
    assert_eq!(status, StatusCode::OK);
    let read_at = first["read_at"].as_str().unwrap().to_owned();
    DateTime::parse_from_rfc3339(&read_at).unwrap();
    let (_, again) = s.post(&format!("/inbox/{}/read", ids[0]), &ada).await;
    assert_eq!(again["read_at"], read_at);
    assert_eq!(
        s.get("/inbox/unread-count", &ada).await.1,
        json!({ "unread": 2 })
    );

    let (_, unread) = s.get("/inbox?unread=true", &ada).await;
    assert_eq!(unread["items"].as_array().unwrap().len(), 2);

    // Mark all.
    assert_eq!(
        s.post("/inbox/read-all", &ada).await,
        (StatusCode::OK, json!({ "marked": 2 }))
    );
    assert_eq!(
        s.post("/inbox/read-all", &ada).await.1,
        json!({ "marked": 0 })
    );
    assert_eq!(
        s.get("/inbox/unread-count", &ada).await.1,
        json!({ "unread": 0 })
    );

    s.cleanup().await;
}

#[tokio::test]
async fn a_user_only_sees_their_own_organization_and_unit() {
    let s = setup().await;
    send(&s.db.conn, common::cipher(), welcome(ADA, ORG, UNIT, "a"))
        .await
        .unwrap();
    s.deliver_all().await;
    let (_, list) = s.get("/inbox", &s.token(ADA, ORG, UNIT)).await;
    let id = list["items"][0]["id"].as_str().unwrap().to_owned();

    for (who, token) in [
        ("Bob, same unit", s.token(BOB, ORG, UNIT)),
        ("Ada, other unit", s.token(ADA, ORG, OTHER_UNIT)),
        ("Ada, other organization", s.token(ADA, OTHER_ORG, UNIT)),
    ] {
        let (_, list) = s.get("/inbox", &token).await;
        assert_eq!(list["items"], json!([]), "{who}");
        assert_eq!(
            s.get("/inbox/unread-count", &token).await.1,
            json!({ "unread": 0 }),
            "{who}"
        );
        let (status, _) = s.post(&format!("/inbox/{id}/read"), &token).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{who}");
        assert_eq!(
            s.post("/inbox/read-all", &token).await.1,
            json!({ "marked": 0 }),
            "{who}"
        );
    }
    // Ada's item is still unread.
    assert_eq!(
        s.get("/inbox/unread-count", &s.token(ADA, ORG, UNIT))
            .await
            .1,
        json!({ "unread": 1 })
    );
    s.cleanup().await;
}

// ---- the stream --------------------------------------------------------------------------

#[tokio::test]
async fn marking_read_updates_the_unread_count_on_open_pages() {
    let s = setup().await;
    send(&s.db.conn, common::cipher(), welcome(ADA, ORG, UNIT, "a"))
        .await
        .unwrap();
    send(&s.db.conn, common::cipher(), order(ADA, "b", "INV-9"))
        .await
        .unwrap();
    s.deliver_all().await;
    let token = s.token(ADA, ORG, UNIT);
    let mut page = EventStream::open(&s.http, &s.url, &token, None).await;
    assert_eq!(
        page.next_named("unread", SOON).await.unwrap().data,
        json!({ "count": 2 })
    );

    // Read in another tab.
    s.post("/inbox/read-all", &token).await;
    assert_eq!(
        page.next_named("unread", SOON).await.unwrap().data,
        json!({ "count": 0 })
    );
    s.cleanup().await;
}

#[tokio::test]
async fn reconnecting_with_last_event_id_replays_missed_messages() {
    let s = setup().await;
    let token = s.token(ADA, ORG, UNIT);
    send(&s.db.conn, common::cipher(), order(ADA, "1", "INV-1"))
        .await
        .unwrap();
    s.deliver_all().await;
    let mut page = EventStream::open(&s.http, &s.url, &token, None).await;
    page.next_named("unread", SOON).await.unwrap();
    let (_, list) = s.get("/inbox", &token).await;
    let seen = list["items"][0]["id"].as_str().unwrap().to_owned();
    drop(page); // connection lost

    send(&s.db.conn, common::cipher(), order(ADA, "2", "INV-2"))
        .await
        .unwrap();
    send(&s.db.conn, common::cipher(), order(ADA, "3", "INV-3"))
        .await
        .unwrap();
    s.deliver_all().await;

    // EventSource reconnects with the last id it saw.
    let mut page = EventStream::open(&s.http, &s.url, &token, Some(&seen)).await;
    let a = page.next(SOON).await.unwrap();
    let b = page.next(SOON).await.unwrap();
    assert_eq!(
        (a.event.as_str(), a.data["title"].as_str()),
        ("message", Some("Pesanan INV-2 telah dikirim"))
    );
    assert_eq!(
        (b.event.as_str(), b.data["title"].as_str()),
        ("message", Some("Pesanan INV-3 telah dikirim"))
    );
    assert_eq!(page.next(SOON).await.unwrap().data, json!({ "count": 3 }));
    s.cleanup().await;
}

#[tokio::test]
async fn streams_end_on_shutdown_and_when_the_token_expires() {
    let s = setup().await;
    let mut page = EventStream::open(&s.http, &s.url, &s.token(ADA, ORG, UNIT), None).await;
    page.next_named("unread", SOON).await.unwrap();
    s.service.hub.close();
    assert!(page.next(SOON).await.is_none(), "stream ended");

    let s2 = setup().await;
    let short = s2.auth.issue(&Claims {
        user_id: ADA,
        organization_id: ORG,
        unit_id: UNIT,
        expires_at: Utc::now() + chrono::Duration::seconds(2),
    });
    let started = std::time::Instant::now();
    let mut page = EventStream::open(&s2.http, &s2.url, &short, None).await;
    page.next_named("unread", SOON).await.unwrap();
    assert!(page.next(Duration::from_secs(6)).await.is_none());
    let lasted = started.elapsed();
    assert!(
        lasted >= Duration::from_secs(1) && lasted < Duration::from_secs(5),
        "{lasted:?}"
    );
    s.cleanup().await;
    s2.cleanup().await;
}

// ---- authentication ----------------------------------------------------------------------

#[tokio::test]
async fn every_route_needs_a_valid_token() {
    let s = setup().await;
    let other = InboxAuth::from_env(&Env::from_pairs([(
        "MILD_INBOX_JWT_SECRET",
        "another-secret-that-is-32-bytes-long!!",
    )]))
    .unwrap();
    let forged = other.issue(&Claims {
        user_id: ADA,
        organization_id: ORG,
        unit_id: UNIT,
        expires_at: Utc::now() + chrono::Duration::minutes(5),
    });
    let expired = s.auth.issue(&Claims {
        user_id: ADA,
        organization_id: ORG,
        unit_id: UNIT,
        expires_at: Utc::now() - chrono::Duration::minutes(5),
    });
    let routes = [
        ("GET", "/inbox"),
        ("GET", "/inbox/unread-count"),
        ("POST", "/inbox/read-all"),
        ("POST", "/inbox/00000000-0000-0000-0000-000000000000/read"),
        ("GET", "/inbox/stream"),
    ];
    for (method, path) in routes {
        let url = format!("{}{path}", s.url);
        let req = |token: Option<&str>| {
            let r = match method {
                "GET" => s.http.get(&url),
                _ => s.http.post(&url),
            };
            match token {
                Some(t) => r.bearer_auth(t),
                None => r,
            }
        };
        for (case, token, expected) in [
            ("no token", None, "missing access token"),
            (
                "other secret",
                Some(forged.as_str()),
                "invalid access token signature",
            ),
            ("expired", Some(expired.as_str()), "access token expired"),
            ("garbage", Some("not.a.token"), "malformed access token"),
        ] {
            let r = req(token).send().await.unwrap();
            assert_eq!(
                r.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}: {case}"
            );
            let body: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
            assert_eq!(body["error"], expected, "{method} {path}: {case}");
        }
    }
    // The token may also come as ?access_token= (what EventSource can do).
    let token = s.token(ADA, ORG, UNIT);
    let r = s
        .http
        .get(format!("{}/inbox", s.url))
        .query(&[("access_token", &token)])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    s.cleanup().await;
}

#[tokio::test]
async fn bad_parameters_are_rejected() {
    let s = setup().await;
    let ada = s.token(ADA, ORG, UNIT);
    assert_eq!(
        s.get("/inbox?limit=ten", &ada).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.get("/inbox?before=nope", &ada).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.post("/inbox/nope/read", &ada).await.0,
        StatusCode::NOT_FOUND
    );
    s.cleanup().await;
}

// ---- delivery ------------------------------------------------------------------------------

#[tokio::test]
async fn inbox_recipient_must_be_a_user_id() {
    let s = setup().await;
    let n = Notification::new(ORG, UNIT, Channel::Inbox, "welcome", "ada@example.com", "k")
        .variables(json!({ "name": "Ada" }));
    match send(&s.db.conn, common::cipher(), n).await {
        Err(Error::Invalid(m)) => assert!(m.contains("must be a user id"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Inbox is not offered for every type.
    let n = Notification::new(
        ORG,
        UNIT,
        Channel::Inbox,
        "password_reset",
        ADA.to_string(),
        "k",
    );
    assert!(matches!(
        send(&s.db.conn, common::cipher(), n).await,
        Err(Error::Invalid(_))
    ));
    s.cleanup().await;
}

#[tokio::test]
async fn redelivery_keeps_one_inbox_row_and_one_push() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let hub = InboxHub::new();
    let mut events = hub.subscribe();
    let provider = InboxProvider::new(db.conn.clone(), hub.clone());

    let id = send(&db.conn, common::cipher(), welcome(ADA, ORG, UNIT, "once"))
        .await
        .unwrap()
        .message_id();
    let variables = json!({ "name": "Ada" });
    let msg = OutgoingMessage {
        id,
        organization_id: ORG,
        unit_id: UNIT,
        idempotency_key: "once".into(),
        kind: "welcome".into(),
        channel: Channel::Inbox,
        recipient: ADA.to_string(),
        locale: "en".into(),
        template_locale: "en",
        rendered: Templates::load()
            .unwrap()
            .render("welcome", Channel::Inbox, "en", &variables)
            .unwrap(),
        variables,
        created_at: Utc::now(),
        attempt: 1,
    };
    let first = provider.deliver(&msg).await.unwrap();
    let second = provider.deliver(&msg).await.unwrap();
    assert_eq!(first.provider_message_id, second.provider_message_id);
    assert_eq!(inbox::Entity::find().count(&db.conn).await.unwrap(), 1);
    assert!(events.try_recv().is_ok());
    assert!(events.try_recv().is_err(), "pushed once");
    db.cleanup().await;
}

#[tokio::test]
async fn health_check() {
    let s = setup().await;
    let r = s
        .http
        .get(format!("{}/healthz", s.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&r.text().await.unwrap()).unwrap(),
        json!({ "status": "ok" })
    );
    s.cleanup().await;
}

// ---- CORS ----------------------------------------------------------------------------------

#[tokio::test]
async fn only_listed_origins_get_cors_headers() {
    let s = setup().await;
    let allowed = "https://app.client.example";
    mild_notify::cors::add(&s.db.conn, "https://App.Client.example/", Some(ORG), None)
        .await
        .unwrap()
        .unwrap();
    // This instance reloads right away here; other instances hear it over
    // NOTIFY or within 30 s (see tests/instances.rs).
    s.service.cors.refresh(&s.db.conn).await.unwrap();

    let preflight = |origin: &str| {
        s.http
            .request(reqwest::Method::OPTIONS, format!("{}/inbox/stream", s.url))
            .header("origin", origin)
            .header("access-control-request-method", "GET")
            .header(
                "access-control-request-headers",
                "authorization,last-event-id",
            )
            .send()
    };
    let ok = preflight(allowed).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let h = ok.headers();
    assert_eq!(h["access-control-allow-origin"], allowed);
    let methods = h["access-control-allow-methods"].to_str().unwrap();
    assert!(
        methods.contains("GET") && methods.contains("POST"),
        "{methods}"
    );
    let headers = h["access-control-allow-headers"].to_str().unwrap();
    assert!(
        headers.contains("authorization") && headers.contains("last-event-id"),
        "{headers}"
    );
    assert!(h.get("access-control-allow-credentials").is_none());

    let stranger = preflight("https://evil.example").await.unwrap();
    assert!(
        stranger
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );

    // The actual request carries the header too.
    let token = s.token(ADA, ORG, UNIT);
    let get = s
        .http
        .get(format!("{}/inbox", s.url))
        .header("origin", allowed)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(get.headers()["access-control-allow-origin"], allowed);
    let get = s
        .http
        .get(format!("{}/inbox", s.url))
        .header("origin", "https://evil.example")
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(get.headers().get("access-control-allow-origin").is_none());

    // Health and webhooks are not for browsers.
    let health = s
        .http
        .get(format!("{}/healthz", s.url))
        .header("origin", allowed)
        .send()
        .await
        .unwrap();
    assert!(
        health
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
    s.cleanup().await;
}
