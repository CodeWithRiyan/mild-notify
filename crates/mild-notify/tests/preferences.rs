//! User preferences and quiet hours: send() and the worker honor them, and
//! users manage them over HTTP.

mod common;

use std::sync::Arc;

use chrono::{DateTime, NaiveTime, Utc};
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message, outbox};
use mild_notify::inbox::{Claims, InboxAuth};
use mild_notify::migration::Migrator;
use mild_notify::server::{self, ServerConfig};
use mild_notify::{
    Channel, DeliveryStatus, Env, FileProvider, MessageStatus, Notification, ProviderPool,
    SendOutcome, Templates, Worker, preferences, send,
};
use reqwest::StatusCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const ADA: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad);
const BOB: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00b0);

async fn setup() -> (TestDb, Worker) {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("preference-tests")
        .join(Uuid::now_v7().to_string());
    let inbox_hub = mild_notify::inbox::InboxHub::new();
    let pool = ProviderPool::single(Arc::new(FileProvider::new(&dir)))
        .add(
            Channel::Inbox,
            1,
            Arc::new(mild_notify::inbox::InboxProvider::new(
                db.conn.clone(),
                inbox_hub,
            )),
        )
        .unwrap();
    let worker = Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        common::cipher_arc(),
        Arc::new(pool),
    );
    (db, worker)
}

fn email(kind: &str, key: &str) -> Notification {
    let vars = match kind {
        "password_reset" => {
            json!({ "name": "Ada", "reset_url": "https://x/r", "expires_minutes": 30 })
        }
        _ => json!({ "name": "Ada" }),
    };
    Notification::new(ORG, UNIT, Channel::Email, kind, "ada@example.com", key)
        .variables(vars)
        .user(ADA)
}

async fn status(db: &TestDb, id: Uuid) -> MessageStatus {
    message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap()
        .status
}

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn hm(s: &str) -> NaiveTime {
    NaiveTime::parse_from_str(s, "%H:%M").unwrap()
}

// ---- preferences --------------------------------------------------------------------------

#[tokio::test]
async fn send_honors_preferences_and_logs_why() {
    let (db, _worker) = setup().await;
    preferences::set(&db.conn, ADA, Channel::Email, "welcome", false)
        .await
        .unwrap()
        .unwrap();

    let outcome = send(&db.conn, common::cipher(), email("welcome", "w"))
        .await
        .unwrap();
    let SendOutcome::OptedOut { message_id, reason } = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(reason, "opted out: the user turned off welcome on email");
    assert_eq!(status(&db, *message_id).await, MessageStatus::OptedOut);
    let d = delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(*message_id))
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (d.status, d.error.as_deref()),
        (DeliveryStatus::OptedOut, Some(reason.as_str()))
    );

    // Other types still go; so does the same type for another user, or
    // without a user (no preferences apply).
    assert!(matches!(
        send(
            &db.conn,
            common::cipher(),
            email("order_shipped", "o")
                .variables(json!({"name":"Ada","order_number":"1","tracking_url":"u"}))
        )
        .await
        .unwrap(),
        SendOutcome::Enqueued(_)
    ));
    let for_bob = email("welcome", "b").user(BOB);
    assert!(matches!(
        send(&db.conn, common::cipher(), for_bob).await.unwrap(),
        SendOutcome::Enqueued(_)
    ));
    let mut nobody = email("welcome", "n");
    nobody.user_id = None;
    assert!(matches!(
        send(&db.conn, common::cipher(), nobody).await.unwrap(),
        SendOutcome::Enqueued(_)
    ));
    db.cleanup().await;
}

#[tokio::test]
async fn inbox_messages_are_for_their_recipient() {
    let (db, _worker) = setup().await;
    preferences::set(&db.conn, ADA, Channel::Inbox, preferences::ALL_TYPES, false)
        .await
        .unwrap()
        .unwrap();
    let n = Notification::new(ORG, UNIT, Channel::Inbox, "welcome", ADA.to_string(), "i")
        .variables(json!({ "name": "Ada" }));
    assert!(
        send(&db.conn, common::cipher(), n)
            .await
            .unwrap()
            .is_opted_out()
    );
    db.cleanup().await;
}

#[tokio::test]
async fn worker_rechecks_preferences_before_sending() {
    let (db, worker) = setup().await;
    let id = send(&db.conn, common::cipher(), email("welcome", "w"))
        .await
        .unwrap()
        .message_id();
    preferences::set(&db.conn, ADA, Channel::Email, preferences::ALL_TYPES, false)
        .await
        .unwrap()
        .unwrap();
    let stats = worker.run_once().await.unwrap();
    assert_eq!((stats.opted_out, stats.sent), (1, 0));
    assert_eq!(status(&db, id).await, MessageStatus::OptedOut);
    db.cleanup().await;
}

#[tokio::test]
async fn preferences_reject_unknown_types_and_channels() {
    let (db, _worker) = setup().await;
    let err = preferences::set(&db.conn, ADA, Channel::Email, "newsletter", false)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.to_string(), "unknown notification type \"newsletter\"");
    let err = preferences::set(&db.conn, ADA, Channel::WhatsApp, "password_reset", false)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "notification type \"password_reset\" is not sent on whatsapp"
    );
    db.cleanup().await;
}

// ---- quiet hours ---------------------------------------------------------------------------

#[tokio::test]
async fn non_urgent_email_waits_for_the_end_of_quiet_hours() {
    let (db, worker) = setup().await;
    // Ada lives in Jakarta (UTC+7) and is quiet 22:00-07:00 local.
    preferences::set_quiet_hours(&db.conn, ADA, "Asia/Jakarta", hm("22:00"), hm("07:00"))
        .await
        .unwrap()
        .unwrap();

    let welcome = send(&db.conn, common::cipher(), email("welcome", "w"))
        .await
        .unwrap()
        .message_id();
    let reset = send(&db.conn, common::cipher(), email("password_reset", "r"))
        .await
        .unwrap()
        .message_id();
    let inbox = send(
        &db.conn,
        common::cipher(),
        Notification::new(ORG, UNIT, Channel::Inbox, "welcome", ADA.to_string(), "i")
            .variables(json!({ "name": "Ada" })),
    )
    .await
    .unwrap()
    .message_id();

    // 23:30 in Jakarta.
    let night = utc("2099-11-21T16:30:00Z");
    let stats = worker.run_once_at(night).await.unwrap();
    assert_eq!((stats.deferred, stats.sent), (1, 2), "{stats:?}");
    assert_eq!(
        status(&db, reset).await,
        MessageStatus::Sent,
        "urgent: not held back"
    );
    assert_eq!(
        status(&db, inbox).await,
        MessageStatus::Sent,
        "inbox makes no noise"
    );
    assert_eq!(status(&db, welcome).await, MessageStatus::Pending);
    let row = outbox::Entity::find()
        .filter(outbox::Column::MessageId.eq(welcome))
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    // 07:00 in Jakarta = 00:00 UTC.
    assert_eq!(row.next_at, utc("2099-11-22T00:00:00Z"));
    assert_eq!(row.attempt, 0);
    assert!(
        delivery::Entity::find()
            .filter(delivery::Column::MessageId.eq(welcome))
            .all(&db.conn)
            .await
            .unwrap()
            .is_empty(),
        "waiting is not a delivery"
    );
    // But the trace shows the wait.
    let story: Vec<String> = mild_notify::trace::trace(&db.conn, welcome)
        .await
        .unwrap()
        .unwrap()
        .timeline
        .into_iter()
        .map(|e| e.event)
        .collect();
    assert_eq!(
        story[1],
        "waiting for quiet hours: until 2099-11-22T00:00:00+00:00 (Asia/Jakarta)"
    );

    assert_eq!(
        worker
            .run_once_at(utc("2099-11-21T23:59:59Z"))
            .await
            .unwrap()
            .claimed,
        0
    );
    assert_eq!(
        worker
            .run_once_at(utc("2099-11-22T00:00:00Z"))
            .await
            .unwrap()
            .sent,
        1
    );
    assert_eq!(status(&db, welcome).await, MessageStatus::Sent);
    db.cleanup().await;
}

#[tokio::test]
async fn quiet_hours_are_checked() {
    let (db, _worker) = setup().await;
    let err = preferences::set_quiet_hours(&db.conn, ADA, "Mars/Olympus", hm("22:00"), hm("07:00"))
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().starts_with("unknown time zone"), "{err}");
    let err = preferences::set_quiet_hours(&db.conn, ADA, "UTC", hm("22:00"), hm("22:00"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "quiet hours must not start and end at the same time"
    );
    db.cleanup().await;
}

// ---- over HTTP ------------------------------------------------------------------------------

#[tokio::test]
async fn users_manage_their_own_preferences_over_http() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let secret = "mock-inbox-jwt-secret-0123456789abcdef";
    let env = Env::from_pairs([
        ("MILD_INBOX_JWT_SECRET", secret),
        ("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY),
    ]);
    let service = server::build(
        &env,
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        &ServerConfig::from_env(&env).unwrap(),
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, service.router.clone()).into_future());
    let http = reqwest::Client::new();
    let token = |user| {
        InboxAuth::from_env(&Env::from_pairs([("MILD_INBOX_JWT_SECRET", secret)]))
            .unwrap()
            .issue(&Claims {
                user_id: user,
                organization_id: ORG,
                unit_id: UNIT,
                expires_at: Utc::now() + chrono::Duration::minutes(5),
            })
    };
    let call = |method: reqwest::Method, path: &str, user: Uuid, body: Option<Value>| {
        let mut r = http
            .request(method, format!("{url}{path}"))
            .bearer_auth(token(user));
        if let Some(b) = body {
            r = r
                .body(b.to_string())
                .header("content-type", "application/json");
        }
        r.send()
    };
    let json_of = |r: reqwest::Response| async move {
        serde_json::from_str::<Value>(&r.text().await.unwrap()).unwrap()
    };

    let r = call(reqwest::Method::GET, "/preferences", ADA, None)
        .await
        .unwrap();
    assert_eq!(
        json_of(r).await,
        json!({ "preferences": [], "quiet_hours": null })
    );

    let r = call(
        reqwest::Method::PUT,
        "/preferences",
        ADA,
        Some(json!({ "channel": "whatsapp", "type": "order_shipped", "enabled": false })),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = call(
        reqwest::Method::PUT,
        "/preferences/quiet-hours",
        ADA,
        Some(json!({ "time_zone": "Asia/Jakarta", "starts_at": "22:00", "ends_at": "07:00" })),
    )
    .await
    .unwrap();
    assert_eq!(
        json_of(r).await,
        json!({
            "preferences": [{ "channel": "whatsapp", "type": "order_shipped", "enabled": false }],
            "quiet_hours": { "time_zone": "Asia/Jakarta", "starts_at": "22:00", "ends_at": "07:00" },
        })
    );
    // The stored preference is what send() uses.
    assert!(
        preferences::opted_out(&db.conn, ADA, Channel::WhatsApp, "order_shipped")
            .await
            .unwrap()
            .is_some()
    );

    // Only ever the caller's own.
    let r = call(reqwest::Method::GET, "/preferences", BOB, None)
        .await
        .unwrap();
    assert_eq!(
        json_of(r).await,
        json!({ "preferences": [], "quiet_hours": null })
    );

    for (path, body, expected) in [
        (
            "/preferences",
            json!({ "channel": "fax", "type": "welcome", "enabled": false }),
            "unknown channel \"fax\" (email, whatsapp, inbox)",
        ),
        (
            "/preferences",
            json!({ "channel": "email", "type": "newsletter", "enabled": false }),
            "unknown notification type \"newsletter\"",
        ),
        (
            "/preferences/quiet-hours",
            json!({ "time_zone": "Asia/Jakarta", "starts_at": "25:00", "ends_at": "07:00" }),
            "expected { time_zone, starts_at: \"HH:MM\", ends_at: \"HH:MM\" }",
        ),
    ] {
        let r = call(reqwest::Method::PUT, path, ADA, Some(body))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_of(r).await["error"], expected);
    }

    let r = call(
        reqwest::Method::DELETE,
        "/preferences/quiet-hours",
        ADA,
        None,
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(
        preferences::quiet_hours(&db.conn, ADA)
            .await
            .unwrap()
            .is_none()
    );
    db.cleanup().await;
}
