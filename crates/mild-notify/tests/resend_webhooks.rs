//! Resend delivery, bounce and complaint webhooks through the server's routes,
//! on the database in `MILD_TEST_DATABASE_URL`.
//!
//! Email goes out through ResendProvider to a wiremock Resend (replaying
//! `send_email_200`, whose `email_id` the recorded webhooks refer to). The
//! recorded webhook bodies are POSTed with Svix headers.

mod common;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use common::resend::{
    mock_env, recorded_headers, response, sign_now, webhook_body, webhook_secret,
};
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message};
use mild_notify::migration::Migrator;
use mild_notify::server::{self, ServerConfig, Service};
use mild_notify::webhook::resend::{
    self as rw, BOUNCE_PATH, COMPLAINT_PATH, DELIVERY_PATH, SigningSecret, SvixError,
};
use mild_notify::{
    Channel, DeliveryStatus, MessageStatus, Notification, SendOutcome, Templates, send, suppression,
};
use reqwest::StatusCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const EMAIL_ID: &str = "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794";

struct Setup {
    db: TestDb,
    resend: MockServer,
    service: Service,
    url: String,
    http: reqwest::Client,
}

async fn setup() -> Setup {
    setup_with(&[("RESEND_WEBHOOK_SECRET", webhook_secret())]).await
}

async fn setup_with(secrets: &[(&str, String)]) -> Setup {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let resend = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/emails"))
        .respond_with(response("send_email_200"))
        .mount(&resend)
        .await;
    // Shared settings live in the database; secrets in the environment.
    common::store_settings(
        &db.conn,
        &[
            ("providers.email", "resend"),
            ("resend.from", common::resend::MOCK_FROM),
            ("resend.base_url", &resend.uri()),
        ],
    )
    .await;
    let mut extra = vec![("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY)];
    extra.extend(secrets.iter().map(|(k, v)| (*k, v.as_str())));
    let env = mock_env(&resend.uri(), 0, &extra);
    let config = ServerConfig::from_env(&env).unwrap();
    let templates = Arc::new(Templates::load().unwrap());
    let service = server::build(&env, db.conn.clone(), templates, &config)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, service.router.clone()).into_future());
    Setup {
        db,
        resend,
        service,
        url,
        http: reqwest::Client::new(),
    }
}

impl Setup {
    async fn deliver(&self) -> mild_notify::RunStats {
        self.service.workers[0].run_once().await.unwrap()
    }

    async fn resend_requests(&self) -> usize {
        self.resend.received_requests().await.unwrap().len()
    }

    /// POSTs `body` with fresh, valid Svix headers.
    async fn webhook(&self, route: &str, body: Vec<u8>) -> StatusCode {
        let mut req = self
            .http
            .post(format!("{}{route}", self.url))
            .body(body.clone());
        for (k, v) in sign_now(&body) {
            req = req.header(k, v);
        }
        req.send().await.unwrap().status()
    }

    async fn delivery_for(&self, message_id: Uuid) -> Vec<delivery::Model> {
        delivery::Entity::find()
            .filter(delivery::Column::MessageId.eq(message_id))
            .order_by_asc(delivery::Column::Id)
            .all(&self.db.conn)
            .await
            .unwrap()
    }

    async fn message(&self, id: Uuid) -> message::Model {
        message::Entity::find_by_id(id)
            .one(&self.db.conn)
            .await
            .unwrap()
            .unwrap()
    }
}

fn welcome(to: &str, key: &str) -> Notification {
    Notification::new(ORG, UNIT, Channel::Email, "welcome", to, key)
        .variables(json!({ "name": "Ada" }))
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

/// `suppressions remove` as an operator runs it: the CLI, in its own
/// process, against the shared database. (An in-memory SQLite database
/// cannot be shared with another process; there the library call is used.)
async fn remove_with_cli(db: &TestDb, address: &str) {
    if db.url.contains(":memory:") {
        assert!(
            suppression::remove(&db.conn, Channel::Email, address)
                .await
                .unwrap()
        );
        return;
    }
    let (url, addr) = (db.url.clone(), address.to_owned());
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_mild-notify"))
            .args(["suppressions", "remove", "email", &addr])
            .env("DATABASE_URL", url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("removed: {address} will be sent to again")
    );
}

// ---- done: a bounced address is never sent to again until it is removed -----------

#[tokio::test]
async fn bounced_address_is_never_sent_to_again_until_removed() {
    let s = setup().await;

    // 1. Sent to Ada, accepted by Resend. A second message waits in the outbox.
    let first = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "m1"),
    )
    .await
    .unwrap()
    .message_id();
    assert_eq!(s.deliver().await.sent, 1);
    let queued = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "m2"),
    )
    .await
    .unwrap()
    .message_id();
    assert_eq!(s.resend_requests().await, 1);

    // 2. Resend reports a hard bounce (the recorded webhook).
    assert_eq!(
        s.webhook(BOUNCE_PATH, webhook_body("bounced")).await,
        StatusCode::OK
    );
    let log = s.delivery_for(first).await;
    assert_eq!(log[0].status, DeliveryStatus::Failed);
    assert_eq!(
        log[0].error.as_deref(),
        Some(
            "resend bounced (Permanent/General): The recipient's email provider rejected the email: the address does not exist (550 5.1.1 user unknown)."
        )
    );
    assert_eq!(log[0].error_at, Some(at("2026-11-21T09:00:04.210Z")));
    assert_eq!(s.message(first).await.status, MessageStatus::Failed);
    let entry = suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (entry.reason.as_str(), entry.source.as_str()),
        ("hard_bounce", "resend")
    );

    // 3. Never sent to again: not the queued message...
    let stats = s.deliver().await;
    assert_eq!((stats.suppressed, stats.sent), (1, 0));
    assert_eq!(s.message(queued).await.status, MessageStatus::Suppressed);
    // ...and not new ones, however the address is written.
    for (i, to) in ["ada@example.com", "Ada <ADA@Example.com>"]
        .iter()
        .enumerate()
    {
        let outcome = send(
            &s.db.conn,
            common::cipher(),
            welcome(to, &format!("later-{i}")),
        )
        .await
        .unwrap();
        let SendOutcome::Suppressed { message_id, reason } = &outcome else {
            panic!("{to}: expected Suppressed, got {outcome:?}")
        };
        assert!(
            reason.starts_with("suppressed: hard_bounce (source resend"),
            "{reason}"
        );
        let log = s.delivery_for(*message_id).await;
        assert_eq!(
            (log[0].status, log[0].error.as_deref()),
            (DeliveryStatus::Suppressed, Some(reason.as_str()))
        );
    }
    assert_eq!(s.deliver().await.claimed, 0);
    assert_eq!(s.resend_requests().await, 1, "Resend was not called again");

    // 4. Removed from the list (by an operator): sent again.
    remove_with_cli(&s.db, "ada@example.com").await;
    let again = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "after-removal"),
    )
    .await
    .unwrap();
    assert!(matches!(again, SendOutcome::Enqueued(_)), "{again:?}");
    assert_eq!(s.deliver().await.sent, 1);
    assert_eq!(s.resend_requests().await, 2);

    s.db.cleanup().await;
}

// ---- each event -----------------------------------------------------------------------

#[tokio::test]
async fn delivered_event_moves_the_delivery_forward() {
    let s = setup().await;
    let id = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "d"),
    )
    .await
    .unwrap()
    .message_id();
    s.deliver().await;
    for (event, status) in [
        ("sent", DeliveryStatus::Sent),
        ("delivery_delayed", DeliveryStatus::Sent),
        ("delivered", DeliveryStatus::Delivered),
    ] {
        assert_eq!(
            s.webhook(DELIVERY_PATH, webhook_body(event)).await,
            StatusCode::OK,
            "{event}"
        );
        assert_eq!(s.delivery_for(id).await[0].status, status, "after {event}");
    }
    let d = &s.delivery_for(id).await[0];
    assert_eq!(d.delivered_at, Some(at("2026-11-21T09:00:03.480Z")));
    // A late `sent` does not move it back.
    assert_eq!(
        s.webhook(DELIVERY_PATH, webhook_body("sent")).await,
        StatusCode::OK
    );
    assert_eq!(
        s.delivery_for(id).await[0].status,
        DeliveryStatus::Delivered
    );
    assert_eq!(s.message(id).await.status, MessageStatus::Sent);
    s.db.cleanup().await;
}

#[tokio::test]
async fn complaint_suppresses_the_address_and_leaves_the_delivery() {
    let s = setup().await;
    let id = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "c"),
    )
    .await
    .unwrap()
    .message_id();
    s.deliver().await;
    s.webhook(DELIVERY_PATH, webhook_body("delivered")).await;

    assert_eq!(
        s.webhook(COMPLAINT_PATH, webhook_body("complained")).await,
        StatusCode::OK
    );
    let entry = suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.reason, "complaint");
    assert_eq!(
        entry.detail.as_deref(),
        Some(format!("spam complaint on email {EMAIL_ID}").as_str())
    );
    assert_eq!(
        s.delivery_for(id).await[0].status,
        DeliveryStatus::Delivered
    );
    assert!(
        send(
            &s.db.conn,
            common::cipher(),
            welcome("ada@example.com", "c2")
        )
        .await
        .unwrap()
        .is_suppressed()
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn soft_bounce_fails_the_delivery_but_does_not_suppress() {
    let s = setup().await;
    let id = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "t"),
    )
    .await
    .unwrap()
    .message_id();
    s.deliver().await;
    assert_eq!(
        s.webhook(BOUNCE_PATH, webhook_body("bounced_transient"))
            .await,
        StatusCode::OK
    );
    let d = &s.delivery_for(id).await[0];
    assert_eq!(d.status, DeliveryStatus::Failed);
    assert!(
        d.error
            .as_deref()
            .unwrap()
            .contains("(Transient/MailboxFull)")
    );
    assert!(
        suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
            .await
            .unwrap()
            .is_none()
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn bounce_from_resends_own_list_suppresses_too() {
    let s = setup().await;
    send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "s"),
    )
    .await
    .unwrap();
    s.deliver().await;
    assert_eq!(
        s.webhook(BOUNCE_PATH, webhook_body("bounced_suppressed"))
            .await,
        StatusCode::OK
    );
    let entry = suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
        .await
        .unwrap()
        .unwrap();
    assert!(
        entry
            .detail
            .unwrap()
            .starts_with("bounced (Permanent/Suppressed)")
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn bounce_for_an_unknown_email_still_suppresses_the_address() {
    let s = setup().await;
    // Nothing was sent through mild-notify (another system shares the account).
    assert_eq!(
        s.webhook(BOUNCE_PATH, webhook_body("bounced")).await,
        StatusCode::OK
    );
    assert!(
        suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
            .await
            .unwrap()
            .is_some()
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn report_before_the_delivery_is_recorded_asks_resend_to_retry() {
    let s = setup().await;
    // Enqueued, not yet delivered: the webhook names it through its tag.
    let pending = send(
        &s.db.conn,
        common::cipher(),
        welcome("bob@example.com", "racing"),
    )
    .await
    .unwrap()
    .message_id();
    let mut event: Value = serde_json::from_slice(&webhook_body("delivered")).unwrap();
    event["data"]["tags"]["message_id"] = json!(pending);
    event["data"]["email_id"] = json!("not-recorded-yet");
    let status = s
        .webhook(DELIVERY_PATH, serde_json::to_vec(&event).unwrap())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    s.db.cleanup().await;
}

#[tokio::test]
async fn events_sent_to_the_wrong_route_are_acknowledged_and_ignored() {
    let s = setup().await;
    // A bounce delivered to the delivery route: no suppression.
    assert_eq!(
        s.webhook(DELIVERY_PATH, webhook_body("bounced")).await,
        StatusCode::OK
    );
    assert_eq!(
        s.webhook(COMPLAINT_PATH, webhook_body("bounced")).await,
        StatusCode::OK
    );
    assert!(
        suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
            .await
            .unwrap()
            .is_none()
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn resend_suppressing_an_address_stops_further_calls() {
    let s = setup().await;
    let first = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "q1"),
    )
    .await
    .unwrap()
    .message_id();
    assert_eq!(s.deliver().await.sent, 1);
    assert_eq!(s.resend_requests().await, 1);

    // Resend took the call but sent nothing: the address is on its own list.
    assert_eq!(
        s.webhook(BOUNCE_PATH, webhook_body("suppressed")).await,
        StatusCode::OK
    );
    let d = &s.delivery_for(first).await[0];
    assert_eq!(d.status, DeliveryStatus::Failed);
    assert!(
        d.error
            .as_deref()
            .unwrap()
            .starts_with("resend Resend suppressed it (OnAccountSuppressionList)")
    );
    assert_eq!(s.message(first).await.status, MessageStatus::Failed);
    let entry = suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (entry.reason.as_str(), entry.source.as_str()),
        ("hard_bounce", "resend")
    );

    // Later messages to Ada cost no API call, so no quota.
    for i in 0..3 {
        let outcome = send(
            &s.db.conn,
            common::cipher(),
            welcome("ada@example.com", &format!("q-later-{i}")),
        )
        .await
        .unwrap();
        assert!(outcome.is_suppressed(), "{outcome:?}");
    }
    assert_eq!(s.deliver().await.claimed, 0);
    assert_eq!(s.resend_requests().await, 1, "no further calls to Resend");
    s.db.cleanup().await;
}

#[tokio::test]
async fn resend_failing_to_send_marks_the_message_failed_without_suppressing() {
    let s = setup().await;
    let id = send(
        &s.db.conn,
        common::cipher(),
        welcome("ada@example.com", "f"),
    )
    .await
    .unwrap()
    .message_id();
    s.deliver().await;
    assert_eq!(
        s.webhook(DELIVERY_PATH, webhook_body("failed")).await,
        StatusCode::OK
    );
    let d = &s.delivery_for(id).await[0];
    assert_eq!(d.status, DeliveryStatus::Failed);
    assert_eq!(
        d.error.as_deref(),
        Some("resend could not send it: The sending domain is not verified.")
    );
    assert_eq!(s.message(id).await.status, MessageStatus::Failed);
    // Our side's problem, not Ada's: she is not suppressed.
    assert!(
        suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
            .await
            .unwrap()
            .is_none()
    );
    s.db.cleanup().await;
}

// ---- signatures --------------------------------------------------------------------------

#[test]
fn recorded_signatures_verify_at_their_recorded_time() {
    let secret = SigningSecret::parse(&webhook_secret()).unwrap();
    for name in [
        "sent",
        "delivered",
        "delivery_delayed",
        "bounced",
        "bounced_transient",
        "bounced_suppressed",
        "complained",
        "suppressed",
        "failed",
    ] {
        let (id, ts, sig) = recorded_headers(name);
        let body = webhook_body(name);
        let headers = headers(&id, ts, &sig);
        let then = DateTime::from_timestamp(ts, 0).unwrap();
        assert_eq!(rw::verify(&secret, &headers, &body, then), Ok(()), "{name}");
        // Our own signer agrees with openssl.
        assert_eq!(secret.sign(&id, ts, &body), sig, "{name}");
        // Replayed later: rejected.
        let later = then + chrono::Duration::minutes(6);
        assert_eq!(
            rw::verify(&secret, &headers, &body, later),
            Err(SvixError::Stale)
        );
    }
}

fn headers(id: &str, ts: i64, sig: &str) -> axum::http::HeaderMap {
    let mut h = axum::http::HeaderMap::new();
    h.insert("svix-id", id.parse().unwrap());
    h.insert("svix-timestamp", ts.to_string().parse().unwrap());
    h.insert("svix-signature", sig.parse().unwrap());
    h
}

#[test]
fn signature_rules() {
    let secret = SigningSecret::parse(&webhook_secret()).unwrap();
    let other = SigningSecret::parse("whsec_YW5vdGhlciBzZWNyZXQ=").unwrap();
    let body = webhook_body("bounced");
    let now = Utc::now();
    let ts = now.timestamp();
    let good = secret.sign("msg_1", ts, &body);
    let check = |h: &axum::http::HeaderMap, b: &[u8]| rw::verify(&secret, h, b, now);

    assert_eq!(check(&headers("msg_1", ts, &good), &body), Ok(()));
    // During secret rotation several signatures are sent; one valid is enough.
    let rotated = format!("{} v1,AAAA {good}", other.sign("msg_1", ts, &body));
    assert_eq!(check(&headers("msg_1", ts, &rotated), &body), Ok(()));
    // Wrong secret, another id, tampered body, future timestamp, no v1.
    assert_eq!(
        check(
            &headers("msg_1", ts, &other.sign("msg_1", ts, &body)),
            &body
        ),
        Err(SvixError::Signature)
    );
    assert_eq!(
        check(&headers("msg_2", ts, &good), &body),
        Err(SvixError::Signature)
    );
    assert_eq!(
        check(&headers("msg_1", ts, &good), b"{}"),
        Err(SvixError::Signature)
    );
    let future = ts + 6 * 60;
    assert_eq!(
        check(
            &headers("msg_1", future, &secret.sign("msg_1", future, &body)),
            &body
        ),
        Err(SvixError::Stale)
    );
    assert_eq!(
        check(&headers("msg_1", ts, &good.replace("v1,", "v2,")), &body),
        Err(SvixError::Signature)
    );
    assert_eq!(
        check(&axum::http::HeaderMap::new(), &body),
        Err(SvixError::Missing("svix-id"))
    );
    assert!(SigningSecret::parse("whsec_not base64!").is_none());
}

#[tokio::test]
async fn routes_reject_unsigned_stale_or_foreign_webhooks() {
    let s = setup().await;
    let body = webhook_body("bounced");
    let post = |route: &'static str, headers: Vec<(&'static str, String)>| {
        let mut req = s.http.post(format!("{}{route}", s.url)).body(body.clone());
        for (k, v) in headers {
            req = req.header(k, v);
        }
        req.send()
    };
    // No headers.
    assert_eq!(
        post(BOUNCE_PATH, vec![]).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    // The recorded headers are genuine but old: a replay.
    let (id, ts, sig) = recorded_headers("bounced");
    let replay = vec![
        ("svix-id", id),
        ("svix-timestamp", ts.to_string()),
        ("svix-signature", sig),
    ];
    assert_eq!(
        post(BOUNCE_PATH, replay).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(
        suppression::find(&s.db.conn, Channel::Email, "ada@example.com")
            .await
            .unwrap()
            .is_none()
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn each_route_checks_its_own_secret() {
    let delivery_secret = "whsec_ZGVsaXZlcnktcm91dGUtc2VjcmV0";
    let s = setup_with(&[
        ("RESEND_WEBHOOK_SECRET_DELIVERY", delivery_secret.to_owned()),
        ("RESEND_WEBHOOK_SECRET_BOUNCE", webhook_secret()),
    ])
    .await;
    // Signed with the bounce secret: fine on the bounce route, not on delivery.
    assert_eq!(
        s.webhook(BOUNCE_PATH, webhook_body("bounced")).await,
        StatusCode::OK
    );
    assert_eq!(
        s.webhook(DELIVERY_PATH, webhook_body("delivered")).await,
        StatusCode::UNAUTHORIZED
    );
    // No secret for complaints and no fallback: the route is not there.
    assert_eq!(
        s.webhook(COMPLAINT_PATH, webhook_body("complained")).await,
        StatusCode::NOT_FOUND
    );
    s.db.cleanup().await;
}
