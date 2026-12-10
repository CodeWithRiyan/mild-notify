//! Failover through the whole path: send() -> outbox -> Worker -> ProviderPool,
//! on the database in `MILD_TEST_DATABASE_URL`.
//!
//! The pool is built the way the service builds it, `ProviderPool::from_env`,
//! from a mock environment: `MILD_EMAIL_PROVIDERS=resend,smtp` and mock keys.
//! Resend is a wiremock server replaying the recorded fixtures; SMTP is a fake
//! SMTP server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::resend::{mock_env, response};
use common::smtp::FakeSmtp;
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message};
use mild_notify::migration::Migrator;
use mild_notify::provider::{BreakerState, ManualClock};
use mild_notify::{
    Channel, DeliveryStatus, MessageStatus, Notification, Outcome, ProviderPool, Templates, Worker,
    send,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
/// The breaker's cooling period. The tests move a manual clock past it
/// instead of sleeping: with a real clock, a slow run (PostgreSQL, a busy
/// machine) could pass the cooling period while the circuit is supposed to
/// be open, and the provider would legitimately get its trial call early.
const COOLING: Duration = Duration::from_secs(30);

struct Setup {
    db: TestDb,
    resend: MockServer,
    smtp: FakeSmtp,
    pool: Arc<ProviderPool>,
    worker: Worker,
    clock: ManualClock,
}

async fn setup() -> Setup {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let resend = MockServer::start().await;
    let smtp = FakeSmtp::start().await;
    let cooling = COOLING.as_secs_f64().to_string();
    let env = mock_env(
        &resend.uri(),
        smtp.port,
        &[
            ("MILD_EMAIL_PROVIDERS", "resend,smtp"),
            ("MILD_BREAKER_FAILURE_THRESHOLD", "5"),
            ("MILD_BREAKER_COOLING_SECS", &cooling),
        ],
    );
    let clock = ManualClock::default();
    let pool = Arc::new(
        ProviderPool::from_env(&env)
            .unwrap()
            .with_clock(clock.clock()),
    );
    assert_eq!(pool.providers(Channel::Email), ["resend", "smtp"]);
    let templates = Arc::new(Templates::load().unwrap());
    let worker = Worker::new(
        db.conn.clone(),
        templates,
        common::cipher_arc(),
        pool.clone(),
    );
    Setup {
        db,
        resend,
        smtp,
        pool,
        worker,
        clock,
    }
}

fn welcome(key: &str) -> Notification {
    Notification::new(ORG, UNIT, Channel::Email, "welcome", "ada@example.com", key)
        .variables(json!({ "name": "Ada" }))
}

/// Resend answers every request with the recorded 500 `application_error`.
async fn resend_fails(server: &MockServer, expected_requests: u64) {
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/emails"))
        .respond_with(response("error_500_application_error"))
        .expect(expected_requests)
        .mount(server)
        .await;
}

async fn resend_recovers(server: &MockServer, expected_requests: u64) {
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/emails"))
        .respond_with(response("send_email_200"))
        .expect(expected_requests)
        .mount(server)
        .await;
}

async fn deliveries(db: &TestDb, provider: &str, status: DeliveryStatus) -> usize {
    delivery::Entity::find()
        .filter(delivery::Column::Provider.eq(provider))
        .filter(delivery::Column::Status.eq(status))
        .all(&db.conn)
        .await
        .unwrap()
        .len()
}

/// Sends one message in a committed transaction and runs the worker once.
async fn send_and_deliver(s: &Setup, key: &str) -> Uuid {
    let id = send(&s.db.conn, common::cipher(), welcome(key))
        .await
        .unwrap()
        .message_id();
    let stats = s.worker.run_once().await.unwrap();
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{key}: {stats:?}");
    id
}

#[tokio::test]
async fn failing_provider_is_skipped_and_the_next_one_delivers() {
    let s = setup().await;
    resend_fails(&s.resend, 5).await;

    // 1-5: Resend fails each time, SMTP delivers right away (same attempt,
    // no retry delay). The 5th failure in a row opens Resend's circuit.
    for i in 1..=5 {
        let id = send_and_deliver(&s, &format!("m{i}")).await;
        let rows = delivery::Entity::find()
            .filter(delivery::Column::MessageId.eq(id))
            .order_by_asc(delivery::Column::Id)
            .all(&s.db.conn)
            .await
            .unwrap();
        let got: Vec<(&str, DeliveryStatus)> = rows
            .iter()
            .map(|d| (d.provider.as_str(), d.status))
            .collect();
        assert_eq!(
            got,
            [
                ("resend", DeliveryStatus::Failed),
                ("smtp", DeliveryStatus::Sent)
            ]
        );
        assert_eq!(
            rows[0].error.as_deref(),
            Some("transient: resend 500 application_error: An unexpected error occurred.")
        );
    }
    assert!(matches!(
        s.pool.breaker("resend").unwrap().state(),
        BreakerState::Open { .. }
    ));

    // 6-8: the circuit is open. Resend is not called at all; SMTP delivers.
    for i in 6..=8 {
        send_and_deliver(&s, &format!("m{i}")).await;
    }
    s.resend.verify().await; // exactly 5 requests reached Resend
    assert_eq!(deliveries(&s.db, "resend", DeliveryStatus::Failed).await, 5);
    assert_eq!(deliveries(&s.db, "smtp", DeliveryStatus::Sent).await, 8);
    assert_eq!(s.smtp.received().len(), 8);

    // After the cooling period, one trial call goes to Resend. It succeeds,
    // so the circuit closes and Resend is the first choice again.
    resend_recovers(&s.resend, 2).await;
    s.clock.advance(COOLING);
    for i in 9..=10 {
        send_and_deliver(&s, &format!("m{i}")).await;
    }
    assert_eq!(
        s.pool.breaker("resend").unwrap().state(),
        BreakerState::Closed { failures: 0 }
    );
    s.resend.verify().await;
    assert_eq!(deliveries(&s.db, "resend", DeliveryStatus::Sent).await, 2);
    assert_eq!(s.smtp.received().len(), 8, "SMTP no longer needed");

    let sent = message::Entity::find()
        .filter(message::Column::Status.eq(MessageStatus::Sent))
        .all(&s.db.conn)
        .await
        .unwrap();
    assert_eq!(sent.len(), 10);

    s.db.cleanup().await;
}

#[tokio::test]
async fn failed_trial_reopens_the_circuit() {
    let s = setup().await;
    resend_fails(&s.resend, 6).await;
    for i in 1..=5 {
        send_and_deliver(&s, &format!("m{i}")).await;
    }
    s.clock.advance(COOLING);

    // The trial (6th request) fails: open again, SMTP delivers.
    send_and_deliver(&s, "trial").await;
    assert!(matches!(
        s.pool.breaker("resend").unwrap().state(),
        BreakerState::Open { .. }
    ));
    // Still open: skipped without a request.
    send_and_deliver(&s, "after-trial").await;
    s.resend.verify().await;
    assert_eq!(s.smtp.received().len(), 7);

    s.db.cleanup().await;
}

#[tokio::test]
async fn when_every_provider_fails_the_outbox_retries() {
    let s = setup().await;
    resend_fails(&s.resend, 1).await;
    s.smtp.reject_with(Some("421 4.3.2 Service not available"));

    let id = send(&s.db.conn, common::cipher(), welcome("both-down"))
        .await
        .unwrap()
        .message_id();
    let claims = s.worker.claim(chrono::Utc::now(), 10).await.unwrap();
    let outcome = s
        .worker
        .process(&claims[0], chrono::Utc::now())
        .await
        .unwrap();
    let Outcome::Retry { attempt, next_at } = outcome else {
        panic!("expected a retry, got {outcome:?}")
    };
    assert_eq!(attempt, 1);
    assert_eq!(deliveries(&s.db, "resend", DeliveryStatus::Failed).await, 1);
    assert_eq!(deliveries(&s.db, "smtp", DeliveryStatus::Failed).await, 1);

    // SMTP is back when the retry is due.
    s.smtp.reject_with(None);
    resend_fails(&s.resend, 1).await;
    let stats = s.worker.run_once_at(next_at).await.unwrap();
    assert_eq!(stats.sent, 1);
    let msg = message::Entity::find_by_id(id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.status, MessageStatus::Sent);
    assert_eq!(s.smtp.received().len(), 1);

    s.db.cleanup().await;
}

#[tokio::test]
async fn message_problem_is_not_retried_elsewhere() {
    let s = setup().await;
    s.resend.reset().await;
    Mock::given(method("POST"))
        .and(path("/emails"))
        .respond_with(response("error_422_validation_error"))
        .expect(1)
        .mount(&s.resend)
        .await;

    let id = send(&s.db.conn, common::cipher(), welcome("bad-to"))
        .await
        .unwrap()
        .message_id();
    let stats = s.worker.run_once().await.unwrap();
    assert_eq!(stats.failed, 1);
    let msg = message::Entity::find_by_id(id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.status, MessageStatus::Failed);
    assert!(s.smtp.received().is_empty(), "SMTP must not be tried");
    // The provider answered: its circuit stays closed.
    assert_eq!(
        s.pool.breaker("resend").unwrap().state(),
        BreakerState::Closed { failures: 0 }
    );

    s.db.cleanup().await;
}
