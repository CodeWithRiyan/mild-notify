//! Message bodies at rest: encrypted with AES-256-GCM under the key from the
//! environment, and deleted by retention while the records stay.

mod common;

use std::sync::Arc;

use chrono::{Duration, Utc};
use common::{TestDb, test_db};
use mild_notify::crypto::{self, BodyCipher};
use mild_notify::entity::{delivery, inbox, message, outbox};
use mild_notify::migration::Migrator;
use mild_notify::{
    Channel, DeliveryStatus, Env, FileProvider, MessageStatus, Notification, ProviderPool,
    Templates, Worker, retention, send,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const ADA: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad);

fn dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("body-tests")
        .join(Uuid::now_v7().to_string())
}

async fn setup() -> TestDb {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    db
}

fn worker(db: &TestDb, cipher: Arc<BodyCipher>, dir: &std::path::Path) -> Worker {
    let pool = ProviderPool::single(Arc::new(FileProvider::new(dir)));
    Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        cipher,
        Arc::new(pool),
    )
}

fn order(key: &str) -> Notification {
    Notification::new(
        ORG,
        UNIT,
        Channel::Email,
        "order_shipped",
        "ada@example.com",
        key,
    )
    .variables(json!({
        "name": "Ada Lovelace",
        "order_number": "INV-7731",
        "tracking_url": "https://example.com/t/7731",
    }))
}

fn cipher_with(key: &str, old: Option<&str>) -> Arc<BodyCipher> {
    let mut vars = vec![("MILD_ENCRYPTION_KEY", key)];
    if let Some(old) = old {
        vars.push(("MILD_ENCRYPTION_OLD_KEYS", old));
    }
    Arc::new(BodyCipher::from_env(&Env::from_pairs(vars)).unwrap())
}

async fn row(db: &TestDb, id: Uuid) -> message::Model {
    message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap()
}

/// Every byte the database holds for a message, as text.
async fn stored_bytes(db: &TestDb, id: Uuid) -> String {
    let m = row(db, id).await;
    format!(
        "{:?} {:?} {}",
        m.variables,
        m.body.as_deref().map(String::from_utf8_lossy),
        m.recipient
    )
}

// ---- encryption ------------------------------------------------------------------------------

#[tokio::test]
async fn bodies_are_stored_encrypted_and_delivered_decrypted() {
    let db = setup().await;
    let out = dir();
    let id = send(&db.conn, common::cipher(), order("e1"))
        .await
        .unwrap()
        .message_id();

    let m = row(&db, id).await;
    assert_eq!(m.variables, None, "no plaintext column");
    let stored = stored_bytes(&db, id).await;
    for secret in ["Ada Lovelace", "INV-7731", "example.com/t/7731"] {
        assert!(
            !stored.contains(secret),
            "{secret:?} readable in the database: {stored}"
        );
    }
    assert_eq!(
        crypto::body(common::cipher(), &m).unwrap().unwrap()["order_number"],
        "INV-7731"
    );

    // The worker decrypts, renders and delivers.
    assert_eq!(
        worker(&db, common::cipher_arc(), &out)
            .run_once()
            .await
            .unwrap()
            .sent,
        1
    );
    let eml = std::fs::read_to_string(out.join(format!("{id}.eml"))).unwrap();
    assert!(eml.contains("Subject: Order INV-7731 has shipped"), "{eml}");
    db.cleanup().await;
}

#[tokio::test]
async fn a_body_copied_onto_another_message_does_not_open() {
    let db = setup().await;
    let a = send(&db.conn, common::cipher(), order("a"))
        .await
        .unwrap()
        .message_id();
    let b = send(&db.conn, common::cipher(), order("b"))
        .await
        .unwrap()
        .message_id();
    let body_a = row(&db, a).await.body.unwrap();
    message::Entity::update_many()
        .col_expr(message::Column::Body, Expr::value(body_a))
        .filter(message::Column::Id.eq(b))
        .exec(&db.conn)
        .await
        .unwrap();
    assert_eq!(
        crypto::body(common::cipher(), &row(&db, b).await),
        Err(crypto::CryptoError::Decrypt)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn after_a_key_change_old_bodies_open_with_the_old_key_listed() {
    let db = setup().await;
    let out = dir();
    let id = send(&db.conn, common::cipher(), order("k"))
        .await
        .unwrap()
        .message_id();

    // New key, old one forgotten: the worker cannot open it and retries later
    // (an operator can still add the key), it does not fail the message.
    let new_key = "YW5vdGhlci10ZXN0LWtleS1vZi0zMi1ieXRlcy1vayE=";
    let stats = worker(&db, cipher_with(new_key, None), &out)
        .run_once()
        .await
        .unwrap();
    assert_eq!(stats.retried, 1);
    let d = delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(id))
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert!(
        d.error
            .unwrap()
            .contains("add it to MILD_ENCRYPTION_OLD_KEYS")
    );
    assert_eq!(row(&db, id).await.status, MessageStatus::Pending);

    // With the old key listed, it goes out.
    let later = Utc::now() + Duration::seconds(2);
    let w = worker(
        &db,
        cipher_with(new_key, Some(common::TEST_ENCRYPTION_KEY)),
        &out,
    );
    assert_eq!(w.run_once_at(later).await.unwrap().sent, 1);
    db.cleanup().await;
}

#[tokio::test]
async fn plaintext_bodies_from_before_encryption_get_encrypted() {
    let db = setup().await;
    let id = send(&db.conn, common::cipher(), order("legacy"))
        .await
        .unwrap()
        .message_id();
    // Make it look like a row written before encryption existed.
    message::Entity::update_many()
        .col_expr(message::Column::Body, Expr::value(Option::<Vec<u8>>::None))
        .col_expr(
            message::Column::Variables,
            Expr::value(Some(
                json!({ "name": "Ada Lovelace", "order_number": "INV-1", "tracking_url": "u" }),
            )),
        )
        .filter(message::Column::Id.eq(id))
        .exec(&db.conn)
        .await
        .unwrap();
    assert_eq!(
        crypto::encrypt_plaintext_bodies(&db.conn, common::cipher())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        crypto::encrypt_plaintext_bodies(&db.conn, common::cipher())
            .await
            .unwrap(),
        0
    );
    let m = row(&db, id).await;
    assert_eq!(m.variables, None);
    assert!(!stored_bytes(&db, id).await.contains("Ada Lovelace"));
    assert_eq!(
        crypto::body(common::cipher(), &m).unwrap().unwrap()["order_number"],
        "INV-1"
    );
    db.cleanup().await;
}

// ---- retention ---------------------------------------------------------------------------------

async fn age(db: &TestDb, id: Uuid, days: i64) {
    message::Entity::update_many()
        .col_expr(
            message::Column::CreatedAt,
            Expr::value(Utc::now() - Duration::days(days)),
        )
        .filter(message::Column::Id.eq(id))
        .exec(&db.conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn retention_deletes_old_bodies_and_keeps_the_records() {
    let db = setup().await;
    let out = dir();
    let w = worker(&db, common::cipher_arc(), &out);
    let old = send(&db.conn, common::cipher(), order("old"))
        .await
        .unwrap()
        .message_id();
    let recent = send(&db.conn, common::cipher(), order("recent"))
        .await
        .unwrap()
        .message_id();
    assert_eq!(w.run_once().await.unwrap().sent, 2);
    // Still waiting to be sent: keeps its body however old.
    let waiting = send(&db.conn, common::cipher(), order("waiting"))
        .await
        .unwrap()
        .message_id();
    age(&db, old, 31).await;
    age(&db, waiting, 40).await;
    age(&db, recent, 29).await;

    let now = Utc::now();
    assert_eq!(
        retention::run(&db.conn, common::cipher(), 30, now)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        retention::run(&db.conn, common::cipher(), 30, now)
            .await
            .unwrap(),
        0,
        "idempotent"
    );

    let m = row(&db, old).await;
    assert!(m.body.is_none() && m.variables.is_none());
    assert!(m.body_deleted_at.is_some());
    assert_eq!(m.status, MessageStatus::Sent, "the message record stays");
    let d = delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(old))
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (d.status, d.provider.as_str()),
        (DeliveryStatus::Sent, "file"),
        "the delivery record stays"
    );
    assert_eq!(crypto::body(common::cipher(), &m), Ok(None));

    assert!(row(&db, recent).await.body.is_some());
    assert!(row(&db, waiting).await.body.is_some());
    assert_eq!(outbox::Entity::find().count(&db.conn).await.unwrap(), 1);

    // The worker can still send the waiting one.
    assert_eq!(w.run_once().await.unwrap().sent, 1);
    db.cleanup().await;
}

#[tokio::test]
async fn inbox_items_outlive_their_bodies() {
    let db = setup().await;
    let hub = mild_notify::inbox::InboxHub::new();
    let pool = ProviderPool::new(Default::default())
        .add(
            Channel::Inbox,
            1,
            Arc::new(mild_notify::inbox::InboxProvider::new(db.conn.clone(), hub)),
        )
        .unwrap();
    let w = Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        common::cipher_arc(),
        Arc::new(pool),
    );
    let id = send(
        &db.conn,
        common::cipher(),
        Notification::new(ORG, UNIT, Channel::Inbox, "welcome", ADA.to_string(), "w")
            .variables(json!({ "name": "Ada" })),
    )
    .await
    .unwrap()
    .message_id();
    w.run_once().await.unwrap();
    age(&db, id, 31).await;
    retention::run(&db.conn, common::cipher(), 30, Utc::now())
        .await
        .unwrap();

    let scope = mild_notify::inbox::Scope {
        user_id: ADA,
        organization_id: ORG,
        unit_id: UNIT,
    };
    let items = mild_notify::inbox::store::list(
        &db.conn,
        &Templates::load().unwrap(),
        common::cipher(),
        scope,
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(items.len(), 1, "the inbox row stays");
    assert_eq!(items[0]["title"], "welcome");
    assert_eq!(items[0]["body"], "");
    assert_eq!(items[0]["body_deleted"], true);
    assert_eq!(inbox::Entity::find().count(&db.conn).await.unwrap(), 1);
    db.cleanup().await;
}
