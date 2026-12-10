//! WhatsApp status webhooks update the delivery log, end to end, on the
//! database in `MILD_TEST_DATABASE_URL`:
//!
//! send() -> outbox -> Worker -> WhatsAppProvider (wiremock replaying
//! send_template_200, which returns the wamid) -> delivery row `sent`
//! -> POST the recorded status webhooks, with their recorded signatures,
//! to the real axum route -> the delivery row moves on.

mod common;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use common::whatsapp::{
    VERIFY_TOKEN, WAMID, mock_env, recorded_signature, response, sign, webhook_body,
};
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message};
use mild_notify::migration::Migrator;
use mild_notify::webhook::whatsapp::{self, SignatureError, WebhookConfig, verify_signature};
use mild_notify::{
    Channel, DeliveryStatus, MessageStatus, Notification, ProviderPool, Templates, Worker, send,
};
use reqwest::StatusCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer};

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);

/// Timestamps in the recorded webhooks.
fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}
const DELIVERED_AT: i64 = 1795300002;
const FAILED_AT: i64 = 1795300003;
const READ_AT: i64 = 1795300065;

struct Setup {
    db: TestDb,
    /// The mock Graph API (kept alive for the worker).
    _graph: MockServer,
    worker: Worker,
    /// Base URL of the running webhook server.
    url: String,
    http: reqwest::Client,
}

async fn setup() -> Setup {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let graph = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response("send_template_200"))
        .mount(&graph)
        .await;
    let env = mock_env(&graph.uri(), &[("MILD_WHATSAPP_PROVIDERS", "whatsapp")]);
    let pool = Arc::new(ProviderPool::from_env(&env).unwrap());
    let worker = Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        common::cipher_arc(),
        pool,
    );

    // The webhook route, served over real HTTP like in production.
    let app = whatsapp::router(db.conn.clone(), WebhookConfig::from_env(&env).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    Setup {
        db,
        _graph: graph,
        worker,
        url,
        http: reqwest::Client::new(),
    }
}

fn order_shipped(key: &str) -> Notification {
    Notification::new(
        ORG,
        UNIT,
        Channel::WhatsApp,
        "order_shipped",
        "+62 812-3456-7890",
        key,
    )
    .locale("id-ID")
    .variables(json!({
        "name": "Ada",
        "order_number": "INV-42",
        "tracking_url": "https://example.com/t/42",
    }))
}

/// Sends a message and lets the worker deliver it: one delivery row, `sent`,
/// with the recorded wamid.
async fn sent_message(s: &Setup) -> Uuid {
    let id = send(&s.db.conn, common::cipher(), order_shipped("order-42"))
        .await
        .unwrap()
        .message_id();
    assert_eq!(s.worker.run_once().await.unwrap().sent, 1);
    let d = the_delivery(s).await;
    assert_eq!(
        (d.status, d.provider.as_str()),
        (DeliveryStatus::Sent, "whatsapp")
    );
    assert_eq!(d.provider_message_id.as_deref(), Some(WAMID));
    id
}

async fn the_delivery(s: &Setup) -> delivery::Model {
    delivery::Entity::find()
        .filter(delivery::Column::ProviderMessageId.eq(WAMID))
        .one(&s.db.conn)
        .await
        .unwrap()
        .expect("delivery with the recorded wamid")
}

async fn post(s: &Setup, body: Vec<u8>, signature: Option<&str>) -> StatusCode {
    let mut req = s
        .http
        .post(format!("{}{}", s.url, whatsapp::PATH))
        .header("content-type", "application/json")
        .body(body);
    if let Some(sig) = signature {
        req = req.header("X-Hub-Signature-256", sig);
    }
    req.send().await.unwrap().status()
}

/// POSTs a recorded webhook exactly as recorded (body and signature).
async fn post_recorded(s: &Setup, status: &str) -> StatusCode {
    post(s, webhook_body(status), Some(&recorded_signature(status))).await
}

// ---- done: recorded status webhooks update the delivery log ----------------------

#[tokio::test]
async fn recorded_status_webhooks_update_the_delivery_log() {
    let s = setup().await;
    let message_id = sent_message(&s).await;

    assert_eq!(post_recorded(&s, "sent").await, StatusCode::OK);
    let d = the_delivery(&s).await;
    assert_eq!(
        (d.status, d.delivered_at, d.read_at),
        (DeliveryStatus::Sent, None, None)
    );

    assert_eq!(post_recorded(&s, "delivered").await, StatusCode::OK);
    let d = the_delivery(&s).await;
    assert_eq!(d.status, DeliveryStatus::Delivered);
    assert_eq!(d.delivered_at, Some(at(DELIVERED_AT)));
    assert_eq!(d.read_at, None);

    assert_eq!(post_recorded(&s, "read").await, StatusCode::OK);
    let d = the_delivery(&s).await;
    assert_eq!(d.status, DeliveryStatus::Read);
    assert_eq!(d.delivered_at, Some(at(DELIVERED_AT)));
    assert_eq!(d.read_at, Some(at(READ_AT)));
    assert_eq!((d.error, d.error_at), (None, None));

    // Still exactly one delivery row, and the message itself is untouched.
    let rows = delivery::Entity::find().all(&s.db.conn).await.unwrap();
    assert_eq!(rows.len(), 1);
    let m = message::Entity::find_by_id(message_id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.status, MessageStatus::Sent);

    s.db.cleanup().await;
}

#[tokio::test]
async fn recorded_failed_webhook_marks_the_delivery_and_message_failed() {
    let s = setup().await;
    let message_id = sent_message(&s).await;

    assert_eq!(post_recorded(&s, "failed").await, StatusCode::OK);
    let d = the_delivery(&s).await;
    assert_eq!(d.status, DeliveryStatus::Failed);
    assert_eq!(
        d.error.as_deref(),
        Some("whatsapp reported failure 131026: Message undeliverable - Message Undeliverable.")
    );
    assert_eq!(d.error_at, Some(at(FAILED_AT)));
    // The message follows WhatsApp: failed.
    let m = message::Entity::find_by_id(message_id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.status, MessageStatus::Failed);

    s.db.cleanup().await;
}

// ---- never backwards --------------------------------------------------------------

#[tokio::test]
async fn statuses_never_move_backwards() {
    let s = setup().await;
    sent_message(&s).await;

    // Out of order: read first. Read implies delivered.
    assert_eq!(post_recorded(&s, "read").await, StatusCode::OK);
    let message_id = the_delivery(&s).await.message_id;
    for late in ["delivered", "sent", "failed", "read"] {
        assert_eq!(post_recorded(&s, late).await, StatusCode::OK, "{late}");
        let d = the_delivery(&s).await;
        assert_eq!(d.status, DeliveryStatus::Read, "after a late {late}");
        assert_eq!(d.read_at, Some(at(READ_AT)));
        assert_eq!(
            d.delivered_at,
            Some(at(READ_AT)),
            "filled in by read, not moved by {late}"
        );
        assert_eq!(d.error, None);
    }
    // The late `failed` was not applied, so the message did not fail either.
    let m = message::Entity::find_by_id(message_id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.status, MessageStatus::Sent);
    s.db.cleanup().await;
}

#[tokio::test]
async fn failed_is_final_too() {
    let s = setup().await;
    sent_message(&s).await;
    assert_eq!(post_recorded(&s, "delivered").await, StatusCode::OK);
    assert_eq!(post_recorded(&s, "failed").await, StatusCode::OK);
    for late in ["read", "delivered", "sent"] {
        assert_eq!(post_recorded(&s, late).await, StatusCode::OK);
        let d = the_delivery(&s).await;
        assert_eq!(d.status, DeliveryStatus::Failed, "after a late {late}");
        assert_eq!(d.read_at, None);
        assert_eq!(d.delivered_at, Some(at(DELIVERED_AT)));
    }
    s.db.cleanup().await;
}

#[tokio::test]
async fn one_post_can_carry_several_statuses() {
    let s = setup().await;
    sent_message(&s).await;
    // sent, read and delivered for the same message in one POST.
    let mut payload: Value = serde_json::from_slice(&webhook_body("sent")).unwrap();
    let statuses = payload
        .pointer_mut("/entry/0/changes/0/value/statuses")
        .unwrap();
    for status in ["read", "delivered"] {
        let other: Value = serde_json::from_slice(&webhook_body(status)).unwrap();
        let entry = other
            .pointer("/entry/0/changes/0/value/statuses/0")
            .unwrap()
            .clone();
        statuses.as_array_mut().unwrap().push(entry);
    }
    let body = serde_json::to_vec(&payload).unwrap();
    assert_eq!(
        post(&s, body.clone(), Some(&sign(&body))).await,
        StatusCode::OK
    );
    let d = the_delivery(&s).await;
    assert_eq!(d.status, DeliveryStatus::Read);
    assert_eq!(d.read_at, Some(at(READ_AT)));
    s.db.cleanup().await;
}

// ---- signatures ---------------------------------------------------------------------

#[tokio::test]
async fn unsigned_or_tampered_webhooks_are_rejected() {
    let s = setup().await;
    sent_message(&s).await;

    assert_eq!(
        post(&s, webhook_body("read"), None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&s, webhook_body("read"), Some("sha1=abc")).await,
        StatusCode::UNAUTHORIZED
    );
    // The delivered body with the read signature.
    assert_eq!(
        post(
            &s,
            webhook_body("delivered"),
            Some(&recorded_signature("read"))
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    // One byte changed.
    let mut tampered = webhook_body("read");
    let pos = tampered.windows(4).position(|w| w == b"read").unwrap();
    tampered[pos..pos + 4].copy_from_slice(b"sent");
    assert_eq!(
        post(&s, tampered, Some(&recorded_signature("read"))).await,
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(
        the_delivery(&s).await.status,
        DeliveryStatus::Sent,
        "nothing applied"
    );
    s.db.cleanup().await;
}

#[test]
fn signature_check_matches_independently_computed_signatures() {
    let secret = common::whatsapp::app_secret();
    for status in ["sent", "delivered", "read", "failed"] {
        let body = webhook_body(status);
        let sig = recorded_signature(status);
        assert_eq!(
            verify_signature(secret.as_bytes(), Some(&sig), &body),
            Ok(()),
            "{status}"
        );
        // Upper-case hex is the same signature.
        let upper = format!("sha256={}", sig["sha256=".len()..].to_uppercase());
        assert_eq!(
            verify_signature(secret.as_bytes(), Some(&upper), &body),
            Ok(())
        );
        assert_eq!(
            verify_signature(b"another secret", Some(&sig), &body),
            Err(SignatureError::Mismatch)
        );
    }
    let body = webhook_body("sent");
    let check = |h: Option<&str>| verify_signature(secret.as_bytes(), h, &body);
    assert_eq!(check(None), Err(SignatureError::Missing));
    assert_eq!(check(Some("")), Err(SignatureError::Malformed));
    assert_eq!(check(Some("sha256=zz")), Err(SignatureError::Malformed));
    assert_eq!(check(Some("sha256=abcd")), Err(SignatureError::Malformed));
    assert_eq!(
        check(Some(&format!("sha256={}", "0".repeat(64)))),
        Err(SignatureError::Mismatch)
    );
}

// ---- verification handshake ---------------------------------------------------------

#[tokio::test]
async fn verification_handshake_echoes_the_challenge_for_the_right_token() {
    let s = setup().await;
    let get = |token: &str| {
        s.http
            .get(format!("{}{}", s.url, whatsapp::PATH))
            .query(&[
                ("hub.mode", "subscribe"),
                ("hub.verify_token", token),
                ("hub.challenge", "1158201444"),
            ])
            .send()
    };
    let ok = get(VERIFY_TOKEN).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(ok.text().await.unwrap(), "1158201444");
    assert_eq!(
        get("wrong-token").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    s.db.cleanup().await;
}

// ---- reports for deliveries that are not (yet) known --------------------------------

/// A status for a wamid with no delivery row, carrying `callback`.
fn unknown_wamid_status(callback: &str) -> Vec<u8> {
    let mut payload: Value = serde_json::from_slice(&webhook_body("delivered")).unwrap();
    let status = payload
        .pointer_mut("/entry/0/changes/0/value/statuses/0")
        .unwrap();
    status["id"] = json!("wamid.NOT_RECORDED_YET");
    status["biz_opaque_callback_data"] = json!(callback);
    serde_json::to_vec(&payload).unwrap()
}

#[tokio::test]
async fn report_before_the_delivery_is_recorded_asks_meta_to_retry() {
    let s = setup().await;
    // Enqueued, not yet delivered by the worker: its delivery row does not
    // exist yet (in production the worker is committing right now).
    let pending = send(&s.db.conn, common::cipher(), order_shipped("racing"))
        .await
        .unwrap()
        .message_id();
    let body = unknown_wamid_status(&pending.to_string());
    assert_eq!(
        post(&s, body.clone(), Some(&sign(&body))).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // Someone else's message (or garbage callback data): acknowledged, ignored.
    for callback in [Uuid::now_v7().to_string(), "not-a-uuid".into()] {
        let body = unknown_wamid_status(&callback);
        assert_eq!(
            post(&s, body.clone(), Some(&sign(&body))).await,
            StatusCode::OK
        );
    }
    s.db.cleanup().await;
}

#[tokio::test]
async fn other_webhooks_are_acknowledged_and_ignored() {
    let s = setup().await;
    sent_message(&s).await;
    for payload in [
        // An incoming message, not a status.
        json!({ "object": "whatsapp_business_account", "entry": [{ "id": "1", "changes": [{
            "field": "messages",
            "value": { "messaging_product": "whatsapp", "messages": [{ "from": "6281234567890", "id": "wamid.IN", "timestamp": "1795300100", "type": "text", "text": { "body": "hi" } }] } }] }] }),
        // A status mild-notify does not track.
        json!({ "object": "whatsapp_business_account", "entry": [{ "id": "1", "changes": [{
            "field": "messages",
            "value": { "statuses": [{ "id": WAMID, "status": "deleted", "timestamp": "1795300200", "recipient_id": "6281234567890" }] } }] }] }),
        json!({ "object": "page", "entry": [] }),
    ] {
        let body = serde_json::to_vec(&payload).unwrap();
        assert_eq!(
            post(&s, body.clone(), Some(&sign(&body))).await,
            StatusCode::OK
        );
    }
    let bad_json = b"{not json".to_vec();
    assert_eq!(
        post(&s, bad_json.clone(), Some(&sign(&bad_json))).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(the_delivery(&s).await.status, DeliveryStatus::Sent);
    s.db.cleanup().await;
}

#[tokio::test]
async fn numeric_timestamps_are_accepted() {
    let s = setup().await;
    sent_message(&s).await;
    let mut payload: Value = serde_json::from_slice(&webhook_body("delivered")).unwrap();
    payload["entry"][0]["changes"][0]["value"]["statuses"][0]["timestamp"] = json!(DELIVERED_AT);
    let body = serde_json::to_vec(&payload).unwrap();
    assert_eq!(
        post(&s, body.clone(), Some(&sign(&body))).await,
        StatusCode::OK
    );
    assert_eq!(the_delivery(&s).await.delivered_at, Some(at(DELIVERED_AT)));
    s.db.cleanup().await;
}
