//! The suppression list on its own: send() and the worker skip suppressed
//! recipients and say why in the delivery log.

mod common;

use std::sync::Arc;

use chrono::Utc;
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message, outbox};
use mild_notify::migration::Migrator;
use mild_notify::{
    Channel, DeliveryStatus, FileProvider, MessageStatus, Notification, ProviderPool, SendOutcome,
    Templates, Worker, send, suppression,
};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);

async fn setup() -> (TestDb, Worker, std::path::PathBuf) {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("suppression-tests")
        .join(Uuid::now_v7().to_string());
    let pool = ProviderPool::single(Arc::new(FileProvider::new(&dir)));
    let worker = Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        common::cipher_arc(),
        Arc::new(pool),
    );
    (db, worker, dir)
}

fn email(to: &str, key: &str) -> Notification {
    Notification::new(ORG, UNIT, Channel::Email, "welcome", to, key)
        .variables(json!({ "name": "Ada" }))
}

async fn suppress(db: &TestDb, channel: Channel, address: &str) {
    let added = suppression::add(
        &db.conn,
        channel,
        address,
        suppression::HARD_BOUNCE,
        "resend",
        Some("550 5.1.1 user unknown"),
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(added);
}

async fn deliveries_of(db: &TestDb, message_id: Uuid) -> Vec<delivery::Model> {
    delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(message_id))
        .all(&db.conn)
        .await
        .unwrap()
}

fn files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}

#[tokio::test]
async fn send_skips_a_suppressed_recipient_and_logs_why() {
    let (db, worker, dir) = setup().await;
    suppress(&db, Channel::Email, "ada@example.com").await;

    // Same address, written differently.
    let outcome = send(
        &db.conn,
        common::cipher(),
        email("\"Ada L.\" <ADA@Example.com>", "k1"),
    )
    .await
    .unwrap();
    let SendOutcome::Suppressed { message_id, reason } = &outcome else {
        panic!("expected Suppressed, got {outcome:?}");
    };
    assert!(
        reason.starts_with("suppressed: hard_bounce (source resend, since "),
        "{reason}"
    );
    assert!(reason.ends_with(": 550 5.1.1 user unknown"), "{reason}");

    let m = message::Entity::find_by_id(*message_id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.status, MessageStatus::Suppressed);
    assert_eq!(
        outbox::Entity::find().count(&db.conn).await.unwrap(),
        0,
        "nothing to deliver"
    );
    let log = deliveries_of(&db, *message_id).await;
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].status, log[0].provider.as_str()),
        (DeliveryStatus::Suppressed, "suppression")
    );
    assert_eq!(log[0].error.as_deref(), Some(reason.as_str()));

    assert_eq!(worker.run_once().await.unwrap().claimed, 0);
    assert_eq!(files(&dir), 0);

    // The idempotency key still holds: sending it again is a duplicate.
    assert_eq!(
        send(&db.conn, common::cipher(), email("ada@example.com", "k1"))
            .await
            .unwrap(),
        SendOutcome::Duplicate(*message_id)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn queued_message_is_skipped_if_the_address_is_suppressed_meanwhile() {
    let (db, worker, dir) = setup().await;
    let id = send(
        &db.conn,
        common::cipher(),
        email("ada@example.com", "queued"),
    )
    .await
    .unwrap()
    .message_id();
    suppress(&db, Channel::Email, "ada@example.com").await;

    let stats = worker.run_once().await.unwrap();
    assert_eq!((stats.claimed, stats.suppressed, stats.sent), (1, 1, 0));
    assert_eq!(files(&dir), 0, "no provider was called");
    let m = message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.status, MessageStatus::Suppressed);
    let log = deliveries_of(&db, id).await;
    assert_eq!(log[0].status, DeliveryStatus::Suppressed);
    assert!(
        log[0]
            .error
            .as_deref()
            .unwrap()
            .starts_with("suppressed: hard_bounce")
    );
    assert_eq!(outbox::Entity::find().count(&db.conn).await.unwrap(), 0);
    db.cleanup().await;
}

#[tokio::test]
async fn removing_an_address_allows_sending_again() {
    let (db, worker, dir) = setup().await;
    suppress(&db, Channel::Email, "ada@example.com").await;
    assert!(
        send(&db.conn, common::cipher(), email("ada@example.com", "a"))
            .await
            .unwrap()
            .is_suppressed()
    );

    assert!(
        suppression::remove(&db.conn, Channel::Email, "Ada@Example.com")
            .await
            .unwrap()
    );
    assert!(
        !suppression::remove(&db.conn, Channel::Email, "ada@example.com")
            .await
            .unwrap()
    );

    let outcome = send(&db.conn, common::cipher(), email("ada@example.com", "b"))
        .await
        .unwrap();
    assert!(matches!(outcome, SendOutcome::Enqueued(_)), "{outcome:?}");
    assert_eq!(worker.run_once().await.unwrap().sent, 1);
    assert_eq!(files(&dir), 1);
    db.cleanup().await;
}

#[tokio::test]
async fn suppression_is_per_channel_and_address() {
    let (db, _worker, _dir) = setup().await;
    suppress(&db, Channel::Email, "ada@example.com").await;
    suppress(&db, Channel::WhatsApp, "+62 812-3456-7890").await;

    assert!(matches!(
        send(&db.conn, common::cipher(), email("bob@example.com", "bob"))
            .await
            .unwrap(),
        SendOutcome::Enqueued(_)
    ));
    let whatsapp = |to: &str, key: &str| {
        Notification::new(ORG, UNIT, Channel::WhatsApp, "welcome", to, key)
            .variables(json!({ "name": "Ada" }))
    };
    assert!(
        send(&db.conn, common::cipher(), whatsapp("6281234567890", "w1"))
            .await
            .unwrap()
            .is_suppressed()
    );
    assert!(matches!(
        send(&db.conn, common::cipher(), whatsapp("6289999999999", "w2"))
            .await
            .unwrap(),
        SendOutcome::Enqueued(_)
    ));
    db.cleanup().await;
}

#[tokio::test]
async fn adding_twice_keeps_the_first_entry() {
    let (db, _worker, _dir) = setup().await;
    suppress(&db, Channel::Email, "ada@example.com").await;
    let again = suppression::add(
        &db.conn,
        Channel::Email,
        "ADA@example.com",
        suppression::COMPLAINT,
        "resend",
        None,
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!again);
    let entry = suppression::find(&db.conn, Channel::Email, "ada@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (entry.address.as_str(), entry.reason.as_str()),
        ("ada@example.com", "hard_bounce")
    );

    let invalid = suppression::add(
        &db.conn,
        Channel::Email,
        "not an address",
        "manual",
        "cli",
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        invalid.unwrap_err().to_string(),
        "\"not an address\" is not a valid email address"
    );
    assert_eq!(
        suppression::list(&db.conn, None, 10).await.unwrap().len(),
        1
    );
    db.cleanup().await;
}
