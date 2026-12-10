//! replay(message_id): a failed message is sent again only if the user's
//! *current* preferences, quiet hours and the suppression list allow it.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, DurationRound, NaiveTime, Timelike, Utc};
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message, outbox};
use mild_notify::migration::Migrator;
use mild_notify::replay::ReplayError;
use mild_notify::{
    Channel, Delivered, DeliveryStatus, MessageStatus, Notification, OutgoingMessage, PoolConfig,
    Provider, ProviderError, ProviderPool, ReplayOutcome, Templates, Worker, preferences, replay,
    send, suppression,
};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const ADA: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad);

/// An email provider whose next answers the test decides; counts calls.
#[derive(Default)]
struct Scripted {
    answers: Mutex<VecDeque<Result<Delivered, ProviderError>>>,
    calls: Mutex<Vec<String>>,
}

impl Scripted {
    fn answer(&self, r: Result<Delivered, ProviderError>) {
        self.answers.lock().unwrap().push_back(r);
    }
    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }
    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::Email
    }
    async fn deliver(&self, m: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        self.calls.lock().unwrap().push(m.rendered.body.clone());
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(Delivered {
                provider_message_id: Some("ok".into()),
                ..Default::default()
            }))
    }
}

async fn setup() -> (TestDb, Worker, Arc<Scripted>) {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let provider = Arc::new(Scripted::default());
    let pool = ProviderPool::new(PoolConfig::default())
        .add(Channel::Email, 1, provider.clone())
        .unwrap();
    let worker = Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        common::cipher_arc(),
        Arc::new(pool),
    );
    (db, worker, provider)
}

fn welcome(key: &str) -> Notification {
    Notification::new(ORG, UNIT, Channel::Email, "welcome", "ada@example.com", key)
        .variables(json!({ "name": "Ada" }))
        .user(ADA)
}

/// A message to Ada that failed for good (the provider rejected it).
async fn failed_message(db: &TestDb, worker: &Worker, provider: &Scripted, key: &str) -> Uuid {
    provider.answer(Err(ProviderError::permanent(
        "mailbox temporarily disabled",
    )));
    let id = send(&db.conn, common::cipher(), welcome(key))
        .await
        .unwrap()
        .message_id();
    assert_eq!(worker.run_once().await.unwrap().failed, 1);
    assert_eq!(status(db, id).await, MessageStatus::Failed);
    id
}

async fn status(db: &TestDb, id: Uuid) -> MessageStatus {
    message::Entity::find_by_id(id)
        .one(&db.conn)
        .await
        .unwrap()
        .unwrap()
        .status
}

async fn log(db: &TestDb, id: Uuid) -> Vec<delivery::Model> {
    delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(id))
        .order_by_asc(delivery::Column::Id)
        .all(&db.conn)
        .await
        .unwrap()
}

/// The trace's timeline, as text.
async fn timeline(db: &TestDb, id: Uuid) -> Vec<String> {
    mild_notify::trace::trace(&db.conn, id)
        .await
        .unwrap()
        .unwrap()
        .timeline
        .into_iter()
        .map(|e| e.event)
        .collect()
}

async fn queued(db: &TestDb) -> u64 {
    outbox::Entity::find().count(&db.conn).await.unwrap()
}

// ---- done: a replayed message respects current preferences --------------------------

#[tokio::test]
async fn replayed_message_respects_current_preferences() {
    let (db, worker, provider) = setup().await;
    let id = failed_message(&db, &worker, &provider, "welcome-ada").await;
    assert_eq!(provider.calls(), 1);

    // Since the failure, Ada turned welcome emails off.
    preferences::set(&db.conn, ADA, Channel::Email, "welcome", false)
        .await
        .unwrap()
        .unwrap();

    let outcome = replay(&db.conn, id).await.unwrap();
    assert_eq!(
        outcome,
        ReplayOutcome::OptedOut {
            reason: "opted out: the user turned off welcome on email".into()
        }
    );
    assert_eq!(status(&db, id).await, MessageStatus::OptedOut);
    assert_eq!(queued(&db).await, 0, "not enqueued");
    assert_eq!(worker.run_once().await.unwrap().claimed, 0);
    assert_eq!(provider.calls(), 1, "the provider was not called again");
    let last = log(&db, id).await.pop().unwrap();
    assert_eq!(
        (last.status, last.provider.as_str()),
        (DeliveryStatus::OptedOut, "preferences")
    );
    assert_eq!(
        last.error.as_deref(),
        Some("opted out: the user turned off welcome on email")
    );

    // She turns them back on: the replay goes through, and sends.
    preferences::set(&db.conn, ADA, Channel::Email, "welcome", true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay(&db.conn, id).await.unwrap(), ReplayOutcome::Enqueued);
    assert_eq!(status(&db, id).await, MessageStatus::Pending);
    assert_eq!(worker.run_once().await.unwrap().sent, 1);
    assert_eq!(status(&db, id).await, MessageStatus::Sent);
    assert_eq!(provider.calls(), 2);
    // Same message, same (decrypted) content.
    assert_eq!(
        provider.calls.lock().unwrap()[1],
        "Hi Ada,\n\nYour account is ready. Thanks for joining us."
    );

    // History: the failure, the opt-out, the successful send.
    let history: Vec<_> = log(&db, id)
        .await
        .iter()
        .map(|d| (d.attempt, d.status))
        .collect();
    assert_eq!(
        history,
        [
            (Some(1), DeliveryStatus::Failed),
            (None, DeliveryStatus::OptedOut),
            // The count continues after the replay.
            (Some(2), DeliveryStatus::Sent),
        ]
    );
    // The trace tells the whole story, replays included.
    assert_eq!(
        timeline(&db, id).await,
        [
            "sent to mild-notify: welcome by email to a***@e***.com",
            "attempt 1: scripted failed: permanent: mailbox temporarily disabled",
            "replay: refused",
            "not sent: opted out: the user turned off welcome on email",
            "replay: queued again (was opted_out)",
            "attempt 2: scripted accepted it (id ok)",
            "final status: sent",
        ]
    );
    db.cleanup().await;
}

#[tokio::test]
async fn turning_off_the_whole_channel_blocks_the_replay_too() {
    let (db, worker, provider) = setup().await;
    let id = failed_message(&db, &worker, &provider, "a").await;
    preferences::set(&db.conn, ADA, Channel::Email, preferences::ALL_TYPES, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        replay(&db.conn, id).await.unwrap(),
        ReplayOutcome::OptedOut {
            reason: "opted out: the user turned off all email messages".into()
        }
    );
    // A specific type turned back on wins over "all off".
    preferences::set(&db.conn, ADA, Channel::Email, "welcome", true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay(&db.conn, id).await.unwrap(), ReplayOutcome::Enqueued);
    db.cleanup().await;
}

#[tokio::test]
async fn replay_respects_current_quiet_hours() {
    let (db, worker, provider) = setup().await;
    let id = failed_message(&db, &worker, &provider, "q").await;

    // Ada's quiet hours cover "now": from the start of the previous hour to
    // the start of the next one, in UTC.
    // One clock reading for everything below, so a run that straddles an
    // hour boundary still sees "now" inside the window.
    assert_eq!(replay(&db.conn, id).await.unwrap(), ReplayOutcome::Enqueued);
    let now = Utc::now();
    let h = now.hour();
    let at = |hour: u32| NaiveTime::from_hms_opt(hour % 24, 0, 0).unwrap();
    preferences::set_quiet_hours(&db.conn, ADA, "UTC", at(h + 23), at(h + 1))
        .await
        .unwrap()
        .unwrap();

    let stats = worker.run_once_at(now).await.unwrap();
    assert_eq!((stats.deferred, stats.sent), (1, 0));
    assert_eq!(provider.calls(), 1, "held back, not sent");
    let row = outbox::Entity::find().one(&db.conn).await.unwrap().unwrap();
    assert_eq!(row.attempt, 0, "waiting is not a failed attempt");
    let end = row.next_at;
    let next_hour =
        now.duration_trunc(chrono::TimeDelta::hours(1)).unwrap() + chrono::Duration::hours(1);
    assert_eq!(end, next_hour, "waits until the quiet hours end");

    // Not a second early; then it goes.
    assert_eq!(
        worker
            .run_once_at(end - chrono::Duration::seconds(1))
            .await
            .unwrap()
            .claimed,
        0
    );
    assert_eq!(worker.run_once_at(end).await.unwrap().sent, 1);
    assert_eq!(provider.calls(), 2);
    let story = timeline(&db, id).await;
    assert_eq!(
        story[2..5],
        [
            "replay: queued again (was failed)".to_owned(),
            format!("waiting for quiet hours: until {} (UTC)", end.to_rfc3339()),
            "attempt 2: scripted accepted it (id ok)".to_owned(),
        ]
    );
    db.cleanup().await;
}

#[tokio::test]
async fn replay_checks_the_current_suppression_list() {
    let (db, worker, provider) = setup().await;
    let id = failed_message(&db, &worker, &provider, "s").await;
    suppression::add(
        &db.conn,
        Channel::Email,
        "ada@example.com",
        suppression::HARD_BOUNCE,
        "resend",
        None,
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let ReplayOutcome::Suppressed { reason } = replay(&db.conn, id).await.unwrap() else {
        panic!("expected Suppressed")
    };
    assert!(reason.starts_with("suppressed: hard_bounce"), "{reason}");
    assert_eq!(status(&db, id).await, MessageStatus::Suppressed);

    // Removed from the list: the suppressed message can be replayed.
    suppression::remove(&db.conn, Channel::Email, "ada@example.com")
        .await
        .unwrap();
    assert_eq!(replay(&db.conn, id).await.unwrap(), ReplayOutcome::Enqueued);
    assert_eq!(worker.run_once().await.unwrap().sent, 1);
    db.cleanup().await;
}

#[tokio::test]
async fn only_finished_unsent_messages_can_be_replayed() {
    let (db, worker, provider) = setup().await;
    // Still queued: a replay would send it twice.
    let pending = send(&db.conn, common::cipher(), welcome("p"))
        .await
        .unwrap()
        .message_id();
    assert!(matches!(
        replay(&db.conn, pending).await,
        Err(ReplayError::NotReplayable {
            status: MessageStatus::Pending,
            ..
        })
    ));
    // Sent: same.
    worker.run_once().await.unwrap();
    assert!(matches!(
        replay(&db.conn, pending).await,
        Err(ReplayError::NotReplayable {
            status: MessageStatus::Sent,
            ..
        })
    ));
    assert!(matches!(
        replay(&db.conn, Uuid::now_v7()).await,
        Err(ReplayError::NotFound(_))
    ));

    // Body deleted by retention: nothing to send.
    let failed = failed_message(&db, &worker, &provider, "f").await;
    let later: DateTime<Utc> = Utc::now() + chrono::Duration::days(31);
    assert_eq!(
        mild_notify::retention::run(&db.conn, common::cipher(), 30, later)
            .await
            .unwrap(),
        2
    );
    assert!(matches!(
        replay(&db.conn, failed).await,
        Err(ReplayError::BodyDeleted(_))
    ));
    db.cleanup().await;
}
