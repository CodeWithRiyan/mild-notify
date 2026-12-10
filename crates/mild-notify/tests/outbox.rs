//! send() + Worker + FileProvider, end to end, on the database in
//! `MILD_TEST_DATABASE_URL` (SQLite in memory by default; ci.sh adds PostgreSQL).

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SubsecRound, Utc};
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message, outbox};
use mild_notify::migration::Migrator;
use mild_notify::{
    Channel, Delivered, DeliveryStatus, Error, FileProvider, MessageStatus, Notification, Outcome,
    OutgoingMessage, PoolConfig, Provider, ProviderError, ProviderPool, SendOutcome, Templates,
    Worker, WorkerConfig, send,
};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, TransactionTrait};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);

fn templates() -> Arc<Templates> {
    static TEMPLATES: std::sync::OnceLock<Arc<Templates>> = std::sync::OnceLock::new();
    TEMPLATES
        .get_or_init(|| Arc::new(Templates::load().expect("bundled templates load")))
        .clone()
}

/// A worker that writes into `dir`.
fn file_worker(db: &TestDb, dir: &Path) -> Worker {
    let pool = ProviderPool::single(Arc::new(FileProvider::new(dir)));
    Worker::new(
        db.conn.clone(),
        templates(),
        common::cipher_arc(),
        Arc::new(pool),
    )
}

/// A worker whose only provider is `provider`, with a circuit breaker that
/// does not open (these tests are about the outbox, not the breaker).
fn worker_with(db: &TestDb, provider: Arc<dyn Provider>) -> Worker {
    let mut config = PoolConfig::default();
    config.breaker.failure_threshold = u32::MAX;
    let pool = ProviderPool::new(config)
        .add(Channel::Email, 1, provider)
        .unwrap();
    Worker::new(
        db.conn.clone(),
        templates(),
        common::cipher_arc(),
        Arc::new(pool),
    )
}

async fn setup() -> TestDb {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    db
}

/// A fresh, empty folder for one test's FileProvider.
fn outbox_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("outbox-tests")
        .join(format!("{test}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Visible files in `dir` (temp files start with a dot).
fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn email(key: &str) -> Notification {
    Notification::new(ORG, UNIT, Channel::Email, "welcome", "ada@example.com", key)
        .locale("en-US")
        .variables(json!({ "name": "Ada" }))
}

fn whatsapp(key: &str) -> Notification {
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

fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(6)
}

async fn count<E: EntityTrait>(db: &TestDb) -> u64
where
    E::Model: Sync,
{
    E::find().count(&db.conn).await.unwrap()
}

// ---- the acceptance criteria ------------------------------------------------

#[tokio::test]
async fn message_from_rolled_back_transaction_is_never_sent() {
    let db = setup().await;
    let dir = outbox_dir("rolled-back");
    let worker = file_worker(&db, &dir);

    let tx = db.begin().await.unwrap();
    let outcome = send(&tx, common::cipher(), email("signup-1"))
        .await
        .unwrap();
    assert!(matches!(outcome, SendOutcome::Enqueued(_)));
    tx.rollback().await.unwrap();

    // Even far in the future, there is nothing to deliver.
    let later = now() + chrono::Duration::days(2);
    assert_eq!(worker.run_once().await.unwrap().claimed, 0);
    assert_eq!(worker.run_once_at(later).await.unwrap().claimed, 0);
    assert_eq!(files(&dir), Vec::<String>::new());
    assert_eq!(count::<message::Entity>(&db).await, 0);
    assert_eq!(count::<outbox::Entity>(&db).await, 0);
    assert_eq!(count::<delivery::Entity>(&db).await, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn message_from_committed_transaction_is_written_exactly_once() {
    let db = setup().await;
    let dir = outbox_dir("committed");
    let worker = file_worker(&db, &dir);

    let tx = db.begin().await.unwrap();
    let id = send(&tx, common::cipher(), email("signup-1"))
        .await
        .unwrap()
        .message_id();
    // Not visible to the worker before commit... (SQLite in memory has a single
    // connection, which the open transaction holds; check on PostgreSQL only.)
    if db.backend() == sea_orm::DatabaseBackend::Postgres {
        assert_eq!(worker.run_once().await.unwrap().claimed, 0);
    }
    tx.commit().await.unwrap();

    let stats = worker.run_once().await.unwrap();
    assert_eq!((stats.claimed, stats.sent), (1, 1));
    // Later rounds find nothing more.
    for t in [now(), now() + chrono::Duration::hours(3)] {
        assert_eq!(worker.run_once_at(t).await.unwrap().claimed, 0);
    }

    assert_eq!(files(&dir), [format!("{id}.eml")]);
    let eml = std::fs::read_to_string(dir.join(format!("{id}.eml"))).unwrap();
    for needle in [
        "To: ada@example.com",
        "Subject: Welcome, Ada!",
        "X-Mild-Idempotency-Key: signup-1",
        "Content-Language: en-US",
        &format!("Message-ID: <{id}@mild-notify>"),
        "Hi Ada,\r\n\r\nYour account is ready. Thanks for joining us.",
    ] {
        assert!(eml.contains(needle), "{needle:?} missing from:\n{eml}");
    }

    let msg = message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.status, MessageStatus::Sent);
    assert_eq!(count::<outbox::Entity>(&db).await, 0);
    let deliveries = delivery::Entity::find().all(&db.conn).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, DeliveryStatus::Sent);
    assert_eq!(deliveries[0].provider, "file");
    assert_eq!(
        deliveries[0].provider_message_id.as_deref(),
        Some(&*format!("{id}.eml"))
    );

    db.cleanup().await;
}

// ---- FileProvider -----------------------------------------------------------

#[tokio::test]
async fn whatsapp_message_is_written_as_cloud_api_payload() {
    let db = setup().await;
    let dir = outbox_dir("whatsapp");
    let worker = file_worker(&db, &dir);

    let id = send(&db.conn, common::cipher(), whatsapp("order-42"))
        .await
        .unwrap()
        .message_id();
    assert_eq!(worker.run_once().await.unwrap().sent, 1);

    let name = format!("{id}.whatsapp.json");
    assert_eq!(files(&dir), std::slice::from_ref(&name));
    let payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(&name)).unwrap()).unwrap();
    assert_eq!(
        payload,
        json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": "6281234567890",
            "type": "template",
            "template": {
                "name": "order_shipped",
                "language": { "code": "id" },
                "components": [{
                    "type": "body",
                    "parameters": [
                        { "type": "text", "parameter_name": "name", "text": "Ada" },
                        { "type": "text", "parameter_name": "order_number", "text": "INV-42" },
                        {
                            "type": "text",
                            "parameter_name": "tracking_url",
                            "text": "https://example.com/t/42",
                        },
                    ],
                }],
            },
            "biz_opaque_callback_data": id.to_string(),
        })
    );

    db.cleanup().await;
}

#[tokio::test]
async fn invalid_recipient_fails_permanently_without_retry() {
    let db = setup().await;
    let dir = outbox_dir("invalid-recipient");
    let worker = file_worker(&db, &dir);

    let mut n = email("bad-1");
    n.recipient = "not an address".into();
    let id = send(&db.conn, common::cipher(), n)
        .await
        .unwrap()
        .message_id();

    assert_eq!(worker.run_once().await.unwrap().failed, 1);
    let later = now() + chrono::Duration::days(1);
    assert_eq!(worker.run_once_at(later).await.unwrap().claimed, 0);

    assert!(files(&dir).is_empty());
    let msg = message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.status, MessageStatus::Failed);
    let d = delivery::Entity::find()
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.status, DeliveryStatus::Failed);
    assert!(
        d.error
            .unwrap()
            .starts_with("permanent: invalid email recipient")
    );
    assert!(d.error_at.is_some());

    db.cleanup().await;
}

// ---- idempotency --------------------------------------------------------------

#[tokio::test]
async fn same_key_on_same_channel_is_delivered_once() {
    let db = setup().await;
    let dir = outbox_dir("idempotency");
    let worker = file_worker(&db, &dir);

    let first = send(&db.conn, common::cipher(), email("invoice-7"))
        .await
        .unwrap();
    assert!(matches!(first, SendOutcome::Enqueued(_)));

    // Again in a later transaction: a duplicate, and the caller's transaction
    // stays usable (no unique-violation error aborted it on PostgreSQL).
    let tx = db.begin().await.unwrap();
    let again = send(&tx, common::cipher(), email("invoice-7"))
        .await
        .unwrap();
    assert_eq!(again, SendOutcome::Duplicate(first.message_id()));
    let fresh = send(&tx, common::cipher(), email("invoice-8"))
        .await
        .unwrap();
    assert!(matches!(fresh, SendOutcome::Enqueued(_)));
    // Twice within one transaction is also a duplicate.
    assert!(
        send(&tx, common::cipher(), email("invoice-8"))
            .await
            .unwrap()
            .is_duplicate()
    );
    tx.commit().await.unwrap();

    // Even after delivery, the key stays used.
    worker.run_once().await.unwrap();
    assert!(
        send(&db.conn, common::cipher(), email("invoice-7"))
            .await
            .unwrap()
            .is_duplicate()
    );
    worker.run_once().await.unwrap();

    assert_eq!(files(&dir), {
        let mut v = vec![
            format!("{}.eml", first.message_id()),
            format!("{}.eml", fresh.message_id()),
        ];
        v.sort();
        v
    });
    assert_eq!(count::<message::Entity>(&db).await, 2);
    assert_eq!(count::<delivery::Entity>(&db).await, 2);

    db.cleanup().await;
}

#[tokio::test]
async fn same_key_on_other_channel_or_organization_is_separate() {
    let db = setup().await;
    let dir = outbox_dir("idempotency-scope");
    let worker = file_worker(&db, &dir);

    let key = "order-42";
    let mut other_org = email(key);
    other_org.organization_id = Uuid::now_v7();
    for n in [email(key), whatsapp(key), other_org] {
        assert!(matches!(
            send(&db.conn, common::cipher(), n).await.unwrap(),
            SendOutcome::Enqueued(_)
        ));
    }
    assert_eq!(worker.run_once().await.unwrap().sent, 3);
    assert_eq!(files(&dir).len(), 3);

    db.cleanup().await;
}

#[tokio::test]
async fn invalid_notification_writes_nothing() {
    let db = setup().await;
    let cases = [
        (email(""), "idempotency_key is empty"),
        (email(&"k".repeat(256)), "longer than 255"),
        (
            email("ok").variables(json!(["not", "an", "object"])),
            "must be a JSON object",
        ),
        (
            email("ok").variables(json!({})),
            r#""welcome" needs variable(s) ["name"]"#,
        ),
        (
            email("ok").variables(json!({ "name": null })),
            r#"needs variable(s) ["name"]"#,
        ),
        (
            email("ok").variables(json!({ "name": "Ada", "nickname": "A" })),
            r#"does not declare variable(s) ["nickname"]"#,
        ),
        (
            Notification::new(ORG, UNIT, Channel::Email, "welcome", " ", "ok")
                .variables(json!({ "name": "Ada" })),
            "recipient is empty",
        ),
        (
            Notification::new(
                ORG,
                UNIT,
                Channel::Email,
                "newsletter",
                "a@example.com",
                "ok",
            ),
            r#"unknown notification type "newsletter""#,
        ),
        (
            Notification::new(
                ORG,
                UNIT,
                Channel::WhatsApp,
                "password_reset",
                "+6281234567890",
                "ok",
            ),
            r#""password_reset" does not support channel whatsapp"#,
        ),
    ];
    for (n, expected) in cases {
        match send(&db.conn, common::cipher(), n).await {
            Err(Error::Invalid(msg)) => {
                assert!(msg.contains(expected), "{msg:?} lacks {expected:?}")
            }
            other => panic!("expected Invalid({expected:?}), got {other:?}"),
        }
    }
    assert_eq!(count::<message::Entity>(&db).await, 0);
    db.cleanup().await;
}

// ---- templates ------------------------------------------------------------------

#[tokio::test]
async fn messages_are_rendered_in_their_locale() {
    let db = setup().await;
    let dir = outbox_dir("locales");
    let worker = file_worker(&db, &dir);

    let reset = |locale: &str, key: &str| {
        Notification::new(
            ORG,
            UNIT,
            Channel::Email,
            "password_reset",
            "ada@example.com",
            key,
        )
        .locale(locale)
        .variables(json!({
            "name": "Ada",
            "reset_url": "https://example.com/r/1",
            "expires_minutes": 15,
        }))
    };
    let id = send(&db.conn, common::cipher(), reset("id-ID", "r-id"))
        .await
        .unwrap()
        .message_id();
    let fr = send(&db.conn, common::cipher(), reset("fr-FR", "r-fr"))
        .await
        .unwrap()
        .message_id();
    assert_eq!(worker.run_once().await.unwrap().sent, 2);

    // Long lines are quoted-printable encoded: join the soft line breaks.
    let read = |id: Uuid| {
        std::fs::read_to_string(dir.join(format!("{id}.eml")))
            .unwrap()
            .replace("=\r\n", "")
    };
    let indonesian = read(id);
    assert!(
        indonesian.contains("Subject: Atur ulang kata sandi Anda"),
        "{indonesian}"
    );
    assert!(indonesian.contains("dalam 15 menit"), "{indonesian}");
    assert!(
        indonesian.contains("Content-Language: id-ID"),
        "{indonesian}"
    );
    // No French templates: English.
    let french = read(fr);
    assert!(french.contains("Subject: Reset your password"), "{french}");
    assert!(french.contains("within 15 minutes"), "{french}");

    db.cleanup().await;
}

#[tokio::test]
async fn message_that_cannot_be_rendered_fails_without_retry() {
    use sea_orm::ActiveValue::Set;
    let db = setup().await;
    let dir = outbox_dir("unrenderable");
    let worker = file_worker(&db, &dir);

    // Written directly, as if queued before its type was removed.
    let id = Uuid::now_v7();
    let t = now();
    message::Entity::insert(message::ActiveModel {
        id: Set(id),
        organization_id: Set(ORG),
        unit_id: Set(UNIT),
        idempotency_key: Set("old-1".into()),
        kind: Set("retired_type".into()),
        recipient: Set("ada@example.com".into()),
        channel: Set(Channel::Email),
        locale: Set("en".into()),
        variables: Set(Some(json!({}))),
        status: Set(MessageStatus::Pending),
        created_at: Set(t),
        updated_at: Set(t),
        user_id: Set(None),
        body: Set(None),
        body_deleted_at: Set(None),
        recipient_hash: Set(None),
    })
    .exec(&db.conn)
    .await
    .unwrap();
    outbox::Entity::insert(outbox::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(id),
        attempt: Set(0),
        next_at: Set(t),
        lease_until: Set(None),
        lease_token: Set(None),
    })
    .exec(&db.conn)
    .await
    .unwrap();

    assert_eq!(worker.run_once_at(t).await.unwrap().failed, 1);
    assert!(files(&dir).is_empty());
    let d = delivery::Entity::find()
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        d.error.as_deref(),
        Some(r#"permanent: cannot render: unknown notification type "retired_type""#)
    );

    db.cleanup().await;
}

// ---- leases -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_workers_never_claim_the_same_row() {
    let db = setup().await;
    const MESSAGES: usize = 40;
    for i in 0..MESSAGES {
        send(&db.conn, common::cipher(), email(&format!("bulk-{i}")))
            .await
            .unwrap();
    }

    let start = Arc::new(tokio::sync::Barrier::new(4));
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let worker = Worker::new(
            db.conn.clone(),
            templates(),
            common::cipher_arc(),
            Arc::new(ProviderPool::new(PoolConfig::default())),
        );
        let start = start.clone();
        tasks.push(tokio::spawn(async move {
            start.wait().await;
            let mut mine = Vec::new();
            loop {
                let batch = worker.claim(Utc::now(), 3).await.unwrap();
                if batch.is_empty() {
                    return mine;
                }
                mine.extend(batch.into_iter().map(|c| c.outbox_id));
            }
        }));
    }
    let mut all = Vec::new();
    for t in tasks {
        all.extend(t.await.unwrap());
    }
    let unique: HashSet<_> = all.iter().collect();
    assert_eq!(all.len(), MESSAGES, "every row claimed once");
    assert_eq!(unique.len(), MESSAGES, "no row claimed twice");

    db.cleanup().await;
}

#[tokio::test]
async fn lease_blocks_other_workers_until_it_expires() {
    let db = setup().await;
    let dir = outbox_dir("lease");
    let config = WorkerConfig {
        lease: Duration::from_secs(30),
        ..WorkerConfig::default()
    };
    let a = file_worker(&db, &dir).with_config(config.clone());
    let b = file_worker(&db, &dir).with_config(config);

    let id = send(&db.conn, common::cipher(), email("lease-1"))
        .await
        .unwrap()
        .message_id();
    let t0 = now();
    let a_claim = a.claim(t0, 10).await.unwrap();
    assert_eq!(a_claim.len(), 1);
    assert_eq!(a_claim[0].message_id, id);

    // Held: nobody else gets it, right up to the end of the lease.
    assert!(b.claim(t0, 10).await.unwrap().is_empty());
    assert!(
        b.claim(t0 + chrono::Duration::seconds(29), 10)
            .await
            .unwrap()
            .is_empty()
    );

    // A stalls past its lease; B takes over and delivers.
    let t1 = t0 + chrono::Duration::seconds(31);
    let b_claim = b.claim(t1, 10).await.unwrap();
    assert_eq!(b_claim.len(), 1);
    assert_ne!(b_claim[0].lease_token, a_claim[0].lease_token);
    assert_eq!(b.process(&b_claim[0], t1).await.unwrap(), Outcome::Sent);

    // A finally gets to it: the row is no longer A's, so nothing is sent or recorded.
    assert_eq!(
        a.process(&a_claim[0], t1).await.unwrap(),
        Outcome::LeaseLost
    );

    assert_eq!(files(&dir), [format!("{id}.eml")]);
    assert_eq!(count::<delivery::Entity>(&db).await, 1);

    db.cleanup().await;
}

#[tokio::test]
async fn stale_owner_cannot_finish_a_row_it_lost() {
    let db = setup().await;
    let dir = outbox_dir("lease-lost");
    let worker = file_worker(&db, &dir);

    send(&db.conn, common::cipher(), email("lease-2"))
        .await
        .unwrap();
    let t0 = now();
    let old = worker.claim(t0, 1).await.unwrap().remove(0);
    let t1 = t0 + chrono::Duration::seconds(61);
    let new = worker.claim(t1, 1).await.unwrap().remove(0);
    assert_eq!(old.outbox_id, new.outbox_id);

    // The old owner delivers while the new owner still holds the row:
    // its result is thrown away, and the row stays with the new owner.
    assert_eq!(worker.process(&old, t1).await.unwrap(), Outcome::LeaseLost);
    assert_eq!(count::<delivery::Entity>(&db).await, 0);
    assert_eq!(worker.process(&new, t1).await.unwrap(), Outcome::Sent);
    assert_eq!(count::<delivery::Entity>(&db).await, 1);
    // Redelivery replaced the same file: still exactly one.
    assert_eq!(files(&dir).len(), 1);

    db.cleanup().await;
}

// ---- retries ------------------------------------------------------------------

/// Fails with a transient error `failures` times, then succeeds.
struct Flaky {
    failures: u32,
    calls: AtomicU32,
}

#[async_trait]
impl Provider for Flaky {
    fn name(&self) -> &str {
        "flaky"
    }
    fn supports(&self, _: Channel) -> bool {
        true
    }
    async fn deliver(&self, m: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(m.attempt, call, "attempt number passed to the provider");
        if call <= self.failures {
            Err(ProviderError::transient(format!("timeout #{call}")))
        } else {
            Ok(Delivered {
                provider_message_id: Some("ok".into()),
                ..Default::default()
            })
        }
    }
}

#[tokio::test]
async fn failed_attempts_back_off_1s_5s_30s_5min_then_hourly() {
    let db = setup().await;
    let flaky = Arc::new(Flaky {
        failures: 7,
        calls: AtomicU32::new(0),
    });
    let worker = worker_with(&db, flaky.clone());
    let id = send(&db.conn, common::cipher(), email("retry-1"))
        .await
        .unwrap()
        .message_id();

    let expected = [1, 5, 30, 300, 3600, 3600, 3600];
    let mut t = now();
    for (i, secs) in expected.into_iter().enumerate() {
        let attempt = i as u32 + 1;
        let stats = worker.run_once_at(t).await.unwrap();
        assert_eq!(stats.retried, 1, "attempt {attempt}");
        let row = outbox::Entity::find().one(&db.conn).await.unwrap().unwrap();
        assert_eq!(row.attempt, attempt as i32);
        assert_eq!(
            row.next_at,
            t + chrono::Duration::seconds(secs),
            "attempt {attempt}"
        );
        assert_eq!(
            (row.lease_until, row.lease_token),
            (None, None),
            "lease released"
        );

        // Not due a microsecond early.
        let early = row.next_at - chrono::Duration::microseconds(1);
        assert_eq!(worker.run_once_at(early).await.unwrap().claimed, 0);
        t = row.next_at;
    }

    // 8th attempt succeeds.
    assert_eq!(worker.run_once_at(t).await.unwrap().sent, 1);
    assert_eq!(flaky.calls.load(Ordering::SeqCst), 8);
    let msg = message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.status, MessageStatus::Sent);
    let failed = delivery::Entity::find()
        .filter(delivery::Column::Status.eq(DeliveryStatus::Failed))
        .count(&db.conn)
        .await
        .unwrap();
    assert_eq!(failed, 7);
    assert_eq!(count::<delivery::Entity>(&db).await, 8);

    db.cleanup().await;
}

#[tokio::test]
async fn max_attempts_gives_up() {
    let db = setup().await;
    let flaky = Arc::new(Flaky {
        failures: 100,
        calls: AtomicU32::new(0),
    });
    let worker = worker_with(&db, flaky.clone()).with_config(WorkerConfig {
        max_attempts: Some(3),
        ..WorkerConfig::default()
    });
    let id = send(&db.conn, common::cipher(), email("retry-2"))
        .await
        .unwrap()
        .message_id();

    let mut t = now();
    for expected in ["retry", "retry", "failed"] {
        let stats = worker.run_once_at(t).await.unwrap();
        let got = if stats.failed == 1 {
            "failed"
        } else if stats.retried == 1 {
            "retry"
        } else {
            "?"
        };
        assert_eq!(got, expected);
        t += chrono::Duration::hours(2);
    }
    assert_eq!(worker.run_once_at(t).await.unwrap().claimed, 0);
    assert_eq!(flaky.calls.load(Ordering::SeqCst), 3);
    let msg = message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.status, MessageStatus::Failed);
    assert_eq!(count::<outbox::Entity>(&db).await, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn run_loop_delivers_and_stops_on_shutdown() {
    let db = setup().await;
    let dir = outbox_dir("run-loop");
    let worker = file_worker(&db, &dir).with_config(WorkerConfig {
        poll_interval: Duration::from_millis(20),
        ..WorkerConfig::default()
    });
    let id = send(&db.conn, common::cipher(), email("loop-1"))
        .await
        .unwrap()
        .message_id();

    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let run = tokio::spawn(async move {
        worker
            .run(async {
                stopped.await.ok();
            })
            .await;
    });
    let file = dir.join(format!("{id}.eml"));
    for _ in 0..250 {
        if file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(file.exists(), "run loop did not deliver");
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap();

    db.cleanup().await;
}
