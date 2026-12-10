//! The outbox worker: claims due rows with a lease, delivers them through a
//! [`Provider`](crate::Provider), and records the result.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, LockBehavior, LockType, Order, Query, SimpleExpr};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, TransactionTrait,
};
use uuid::Uuid;

use crate::crypto::{self, BodyCipher};
use crate::db_time;
use crate::entity::Channel;
use crate::entity::{DeliveryStatus, MessageStatus, delivery, message, outbox};
use crate::gate;
use crate::preferences;
use crate::provider::{
    Attempt, OutgoingMessage, PoolDelivery, ProviderError, ProviderPool, SharedPool,
};
use crate::templates::NotificationType;
use crate::templates::Templates;

/// Wait after the 1st, 2nd, 3rd, 4th failed attempt; every later retry waits an hour.
pub const BACKOFF: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(5 * 60),
    Duration::from_secs(60 * 60),
];

/// Delay before the next try after `failed_attempts` failures (1s, 5s, 30s,
/// 5 min, then hourly).
pub fn backoff(failed_attempts: u32) -> Duration {
    let index = (failed_attempts.max(1) - 1) as usize;
    BACKOFF[index.min(BACKOFF.len() - 1)]
}

/// How a worker claims and retries.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Rows claimed per round.
    pub batch_size: u64,
    /// How long a claim is exclusive. Must be longer than the slowest provider
    /// call; after it expires, another worker may take the row over.
    pub lease: Duration,
    /// Sleep between rounds when the outbox has nothing due.
    pub poll_interval: Duration,
    /// Give up (status `failed`) after this many failed attempts.
    /// `None` keeps retrying hourly.
    pub max_attempts: Option<u32>,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            batch_size: 10,
            lease: Duration::from_secs(60),
            poll_interval: Duration::from_secs(1),
            max_attempts: None,
        }
    }
}

/// An outbox row this worker holds a lease on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The outbox row.
    pub outbox_id: Uuid,
    /// The message.
    pub message_id: Uuid,
    /// Failed attempts before this one.
    pub attempt: u32,
    /// Proof of ownership: finishing only works while the row still has it.
    pub lease_token: Uuid,
}

/// What happened to one claimed row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Delivered; the outbox row is gone and the message is `sent`.
    Sent,
    /// Failed; tries again at `next_at`.
    Retry {
        /// Failed attempts so far.
        attempt: u32,
        /// When it is tried again.
        next_at: DateTime<Utc>,
    },
    /// Failed for good; the outbox row is gone and the message is `failed`.
    Failed,
    /// The lease expired and another worker took the row over; nothing was recorded.
    LeaseLost,
    /// The message was already finished or deleted; the stale outbox row was dropped.
    Skipped,
    /// The recipient was suppressed meanwhile: not sent, message `suppressed`.
    Suppressed,
    /// The user turned it off meanwhile: not sent, message `opted_out`.
    OptedOut,
    /// The user's quiet hours: the row waits until `until` (not an attempt).
    Deferred {
        /// When the quiet hours end.
        until: DateTime<Utc>,
    },
}

/// What one round did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunStats {
    /// Rows claimed.
    pub claimed: usize,
    /// Delivered.
    pub sent: usize,
    /// Failed, tried again later.
    pub retried: usize,
    /// Failed for good.
    pub failed: usize,
    /// Taken over by another worker.
    pub lease_lost: usize,
    /// Already finished; dropped.
    pub skipped: usize,
    /// Not sent: the address is suppressed.
    pub suppressed: usize,
    /// Not sent: the user opted out.
    pub opted_out: usize,
    /// Waiting for the user's quiet hours.
    pub deferred: usize,
}

/// Delivers queued messages. See the guide's Delivery chapter.
pub struct Worker {
    db: DatabaseConnection,
    templates: Arc<Templates>,
    cipher: Arc<BodyCipher>,
    pool: SharedPool,
    config: WorkerConfig,
}

impl Worker {
    /// `templates` comes from [`Templates::load`] at startup, so a worker
    /// cannot run with unchecked templates. `pool` decides which provider
    /// delivers each message; share one pool between workers so they share
    /// its circuit breakers.
    /// `cipher` opens the message bodies (see [`crate::crypto`]).
    pub fn new(
        db: DatabaseConnection,
        templates: Arc<Templates>,
        cipher: Arc<BodyCipher>,
        pool: Arc<ProviderPool>,
    ) -> Self {
        Self::with_shared_pool(db, templates, cipher, SharedPool::new(pool))
    }

    /// A worker whose pool can be replaced while it runs (the server
    /// rebuilds it when settings change).
    pub fn with_shared_pool(
        db: DatabaseConnection,
        templates: Arc<Templates>,
        cipher: Arc<BodyCipher>,
        pool: SharedPool,
    ) -> Self {
        let worker = Self {
            db,
            templates,
            cipher,
            pool,
            config: WorkerConfig::default(),
        };
        worker.check_lease();
        worker
    }

    /// The same worker with `config`.
    pub fn with_config(mut self, config: WorkerConfig) -> Self {
        self.config = config;
        self.check_lease();
        self
    }

    /// Warns when one message could outlast its lease: the pool may call every
    /// provider of a channel in turn, each up to the call timeout.
    fn check_lease(&self) {
        let pool = self.pool.current();
        let worst = pool.config().call_timeout * pool.max_chain_len() as u32;
        if worst >= self.config.lease {
            tracing::warn!(
                lease = ?self.config.lease,
                worst_case = ?worst,
                "the worker lease is shorter than the provider timeout times the longest provider list; \
                 a slow message could be taken over by another worker and sent twice"
            );
        }
    }

    /// Its configuration.
    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    /// When the user's quiet hours end (and their time zone), if this
    /// message must wait for them: email and WhatsApp, non-urgent types, a
    /// known user with quiet hours.
    async fn quiet_until(
        &self,
        m: &message::Model,
        now: DateTime<Utc>,
    ) -> Result<Option<(DateTime<Utc>, String)>, DbErr> {
        let urgent = NotificationType::find(&m.kind).is_some_and(|t| t.urgent);
        let (Some(user), false, false) = (m.user_id, urgent, m.channel == Channel::Inbox) else {
            return Ok(None);
        };
        Ok(preferences::quiet_hours(&self.db, user)
            .await?
            .and_then(|q| preferences::quiet_until(&q, now).map(|t| (db_time(t), q.time_zone))))
    }

    /// Runs rounds until `shutdown` completes. Sleeps `poll_interval` when
    /// nothing was due. A database error is logged and retried after `poll_interval`.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            let busy = match self.run_once().await {
                Ok(stats) => stats.claimed as u64 >= self.config.batch_size,
                Err(e) => {
                    tracing::warn!(error = %e, "outbox round failed");
                    false
                }
            };
            if busy {
                // A full batch: more may be due, go again (unless shutting down).
                tokio::select! {
                    biased;
                    _ = &mut shutdown => return,
                    _ = std::future::ready(()) => {}
                }
            } else {
                tokio::select! {
                    _ = &mut shutdown => return,
                    _ = tokio::time::sleep(self.config.poll_interval) => {}
                }
            }
        }
    }

    /// One round: claim due rows and process them.
    pub async fn run_once(&self) -> Result<RunStats, DbErr> {
        self.run_once_at(Utc::now()).await
    }

    /// One round as if the time were `now` (for tests and tools).
    pub async fn run_once_at(&self, now: DateTime<Utc>) -> Result<RunStats, DbErr> {
        let claims = self.claim(now, self.config.batch_size).await?;
        let mut stats = RunStats {
            claimed: claims.len(),
            ..RunStats::default()
        };
        for claim in &claims {
            match self.process(claim, now).await? {
                Outcome::Sent => stats.sent += 1,
                Outcome::Retry { .. } => stats.retried += 1,
                Outcome::Failed => stats.failed += 1,
                Outcome::LeaseLost => stats.lease_lost += 1,
                Outcome::Skipped => stats.skipped += 1,
                Outcome::Suppressed => stats.suppressed += 1,
                Outcome::OptedOut => stats.opted_out += 1,
                Outcome::Deferred { .. } => stats.deferred += 1,
            }
        }
        Ok(stats)
    }

    /// Takes a lease on up to `limit` due rows in one statement:
    ///
    /// ```sql
    /// UPDATE notify_outbox SET lease_until = $now + lease, lease_token = $token
    /// WHERE id IN (SELECT id FROM notify_outbox
    ///              WHERE next_at <= $now AND (lease_until IS NULL OR lease_until <= $now)
    ///              ORDER BY next_at LIMIT $limit
    ///              FOR UPDATE SKIP LOCKED)      -- PostgreSQL only
    ///   AND (lease_until IS NULL OR lease_until <= $now)
    /// RETURNING id, message_id, attempt, lease_token
    /// ```
    ///
    /// On PostgreSQL, `SKIP LOCKED` makes concurrent workers pass over rows
    /// another worker is claiming. The outer condition is checked again
    /// against the latest row version. SQLite runs one write at a time, so the
    /// statement is atomic there. Either way, two workers never hold the same
    /// row at the same time.
    pub async fn claim(&self, now: DateTime<Utc>, limit: u64) -> Result<Vec<Claim>, DbErr> {
        let now = db_time(now);
        let lease_until = db_time(now + self.config.lease);
        let token = Uuid::now_v7();
        let lease_free = || -> SimpleExpr {
            Expr::col(outbox::Column::LeaseUntil)
                .is_null()
                .or(Expr::col(outbox::Column::LeaseUntil).lte(now))
        };

        let due = Query::select()
            .column(outbox::Column::Id)
            .from(outbox::Entity)
            .and_where(Expr::col(outbox::Column::NextAt).lte(now))
            .and_where(lease_free())
            .order_by(outbox::Column::NextAt, Order::Asc)
            .limit(limit)
            .lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
            .to_owned();
        let update = Query::update()
            .table(outbox::Entity)
            .values([
                (outbox::Column::LeaseUntil, lease_until.into()),
                (outbox::Column::LeaseToken, token.into()),
            ])
            .and_where(Expr::col(outbox::Column::Id).in_subquery(due))
            .and_where(lease_free())
            .returning(Query::returning().columns([
                outbox::Column::Id,
                outbox::Column::MessageId,
                outbox::Column::Attempt,
            ]))
            .to_owned();

        let backend = self.db.get_database_backend();
        let rows = self.db.query_all(backend.build(&update)).await?;
        rows.iter()
            .map(|row| {
                Ok(Claim {
                    outbox_id: row.try_get("", "id")?,
                    message_id: row.try_get("", "message_id")?,
                    attempt: row.try_get::<i32>("", "attempt")?.max(0) as u32,
                    lease_token: token,
                })
            })
            .collect()
    }

    /// Delivers one claimed row and records the result in one transaction,
    /// but only if the lease is still ours.
    pub async fn process(&self, claim: &Claim, now: DateTime<Utc>) -> Result<Outcome, DbErr> {
        let now = db_time(now);
        let message = message::Entity::find_by_id(claim.message_id)
            .one(&self.db)
            .await?;
        let message = match message {
            Some(m) if m.status == MessageStatus::Pending => m,
            _ => {
                let txn = self.db.begin().await?;
                let owned = release(&txn, claim).await?;
                txn.commit().await?;
                return Ok(if owned {
                    Outcome::Skipped
                } else {
                    Outcome::LeaseLost
                });
            }
        };

        // Suppressed or opted out since it was enqueued (an earlier message
        // bounced, the user changed their preferences).
        if let Some(blocked) = gate::check(
            &self.db,
            message.channel,
            &message.recipient,
            message.user_id,
            &message.kind,
        )
        .await?
        {
            let txn = self.db.begin().await?;
            if !release(&txn, claim).await? {
                return lease_lost(txn, claim).await;
            }
            set_message_status(&txn, claim.message_id, blocked.message_status(), now).await?;
            gate::record(&txn, claim.message_id, &blocked, now).await?;
            txn.commit().await?;
            tracing::info!(message_id = %claim.message_id, reason = blocked.reason(), "not sent");
            return Ok(match blocked {
                gate::Blocked::Suppressed(_) => Outcome::Suppressed,
                gate::Blocked::OptedOut(_) => Outcome::OptedOut,
            });
        }

        // Quiet hours: a non-urgent email or WhatsApp message waits for them
        // to end. Not an attempt; nothing is recorded as a delivery.
        if let Some((until, time_zone)) = self.quiet_until(&message, now).await? {
            let txn = self.db.begin().await?;
            if !reschedule(&txn, claim, claim.attempt, until).await? {
                return lease_lost(txn, claim).await;
            }
            crate::entity::message_event::record(
                &txn,
                claim.message_id,
                crate::entity::message_event::DEFERRED,
                format!("until {} ({time_zone})", until.to_rfc3339()),
                now,
            )
            .await?;
            txn.commit().await?;
            tracing::info!(message_id = %claim.message_id, %until, "quiet hours, waiting");
            return Ok(Outcome::Deferred { until });
        }

        // For masking the number in what is logged.
        let (channel, recipient) = (message.channel, message.recipient.clone());
        let scrub = |text: &str| crate::mask::scrub(text, channel, &recipient);
        let variables = crypto::body(&self.cipher, &message);
        let rendered = match variables {
            Ok(Some(variables)) => self
                .templates
                .render(&message.kind, message.channel, &message.locale, &variables)
                .map(|r| (variables, r))
                .map_err(|e| ProviderError::permanent(format!("cannot render: {e}"))),
            Ok(None) => Err(ProviderError::permanent(
                "the message body was deleted by retention",
            )),
            // A key an operator can still add (MILD_ENCRYPTION_OLD_KEYS): retry.
            Err(e @ crypto::CryptoError::UnknownKey(_)) => {
                Err(ProviderError::transient(e.to_string()))
            }
            Err(e) => Err(ProviderError::permanent(e.to_string())),
        };
        let delivery = match rendered {
            // send() checked the type, channel and variables, and the
            // templates were test-rendered at startup, so a render error is
            // rare (e.g. a type removed while messages were queued).
            Err(error) => PoolDelivery {
                attempts: vec![Attempt {
                    provider: "none".into(),
                    result: Err(error),
                }],
                skipped: Vec::new(),
            },
            Ok((variables, rendered)) => {
                let outgoing =
                    OutgoingMessage::from_model(message, variables, rendered, claim.attempt + 1);
                self.pool.current().deliver(&outgoing).await
            }
        };

        let txn = self.db.begin().await?;
        // Every provider call is recorded with this attempt's number, its
        // response and its error, including failures that the next provider
        // made up for.
        let attempt_no = next_attempt_number(&txn, claim.message_id).await?;
        let mut records: Vec<delivery::ActiveModel> = delivery
            .attempts
            .iter()
            .map(|a| match &a.result {
                Ok(d) => delivery::ActiveModel {
                    status: Set(DeliveryStatus::Sent),
                    provider_message_id: Set(d.provider_message_id.clone()),
                    provider_response: Set(d.response.as_deref().map(scrub)),
                    error: Set(None),
                    error_at: Set(None),
                    ..new_delivery(claim, &a.provider, attempt_no, now)
                },
                Err(e) => delivery::ActiveModel {
                    status: Set(DeliveryStatus::Failed),
                    provider_message_id: Set(None),
                    provider_response: Set(e.response().map(scrub)),
                    error: Set(Some(scrub(&e.to_string()))),
                    error_at: Set(Some(now)),
                    ..new_delivery(claim, &a.provider, attempt_no, now)
                },
            })
            .collect();

        let outcome = if let Some((provider, _)) = delivery.delivered() {
            if !release(&txn, claim).await? {
                return lease_lost(txn, claim).await;
            }
            set_message_status(&txn, claim.message_id, MessageStatus::Sent, now).await?;
            tracing::info!(message_id = %claim.message_id, provider, "notification sent");
            Outcome::Sent
        } else {
            let error = delivery.error().expect("not delivered");
            if delivery.attempts.is_empty() {
                // Nothing was called (no provider, or every circuit open):
                // record why.
                records.push(delivery::ActiveModel {
                    status: Set(DeliveryStatus::Failed),
                    provider_message_id: Set(None),
                    error: Set(Some(error.to_string())),
                    error_at: Set(Some(now)),
                    ..new_delivery(claim, "none", attempt_no, now)
                });
            }
            let attempt = claim.attempt + 1;
            let give_up =
                error.is_permanent() || self.config.max_attempts.is_some_and(|max| attempt >= max);
            if give_up {
                if !release(&txn, claim).await? {
                    return lease_lost(txn, claim).await;
                }
                set_message_status(&txn, claim.message_id, MessageStatus::Failed, now).await?;
                tracing::warn!(message_id = %claim.message_id, attempt, %error, "notification failed, giving up");
                Outcome::Failed
            } else {
                let next_at = db_time(now + backoff(attempt));
                if !reschedule(&txn, claim, attempt, next_at).await? {
                    return lease_lost(txn, claim).await;
                }
                tracing::warn!(message_id = %claim.message_id, attempt, %error, %next_at, "notification failed, will retry");
                Outcome::Retry { attempt, next_at }
            }
        };
        if !records.is_empty() {
            delivery::Entity::insert_many(records)
                .exec_without_returning(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(outcome)
    }
}

fn new_delivery(
    claim: &Claim,
    provider: &str,
    attempt: i32,
    now: DateTime<Utc>,
) -> delivery::ActiveModel {
    delivery::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(claim.message_id),
        provider: Set(provider.to_owned()),
        attempt: Set(Some(attempt)),
        created_at: Set(now),
        ..Default::default()
    }
}

/// The number of this attempt: one more than the message's highest so far,
/// so the count continues after a replay.
async fn next_attempt_number(txn: &impl ConnectionTrait, message_id: Uuid) -> Result<i32, DbErr> {
    use sea_orm::QuerySelect;
    let highest: Option<Option<i32>> = delivery::Entity::find()
        .select_only()
        .column_as(delivery::Column::Attempt.max(), "highest")
        .filter(delivery::Column::MessageId.eq(message_id))
        .into_tuple()
        .one(txn)
        .await?;
    Ok(highest.flatten().unwrap_or(0) + 1)
}

async fn lease_lost(txn: sea_orm::DatabaseTransaction, claim: &Claim) -> Result<Outcome, DbErr> {
    txn.rollback().await?;
    tracing::warn!(message_id = %claim.message_id, "lease expired and was taken over; result not recorded");
    Ok(Outcome::LeaseLost)
}

/// Deletes the outbox row if the lease is still ours.
async fn release(txn: &impl ConnectionTrait, claim: &Claim) -> Result<bool, DbErr> {
    let res = outbox::Entity::delete_many()
        .filter(outbox::Column::Id.eq(claim.outbox_id))
        .filter(outbox::Column::LeaseToken.eq(claim.lease_token))
        .exec(txn)
        .await?;
    Ok(res.rows_affected == 1)
}

/// Records a failed attempt and frees the row for `next_at`, if the lease is still ours.
async fn reschedule(
    txn: &impl ConnectionTrait,
    claim: &Claim,
    attempt: u32,
    next_at: DateTime<Utc>,
) -> Result<bool, DbErr> {
    let res = outbox::Entity::update_many()
        .col_expr(outbox::Column::Attempt, Expr::value(attempt as i32))
        .col_expr(outbox::Column::NextAt, Expr::value(next_at))
        .col_expr(
            outbox::Column::LeaseUntil,
            Expr::value(Option::<DateTime<Utc>>::None),
        )
        .col_expr(
            outbox::Column::LeaseToken,
            Expr::value(Option::<Uuid>::None),
        )
        .filter(outbox::Column::Id.eq(claim.outbox_id))
        .filter(outbox::Column::LeaseToken.eq(claim.lease_token))
        .exec(txn)
        .await?;
    Ok(res.rows_affected == 1)
}

async fn set_message_status(
    txn: &impl ConnectionTrait,
    id: Uuid,
    status: MessageStatus,
    now: DateTime<Utc>,
) -> Result<(), DbErr> {
    message::Entity::update_many()
        .col_expr(message::Column::Status, Expr::value(status))
        .col_expr(message::Column::UpdatedAt, Expr::value(now))
        .filter(message::Column::Id.eq(id))
        .exec(txn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::backoff;
    use std::time::Duration;

    #[test]
    fn backoff_schedule() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 5, 30, 300, 3600, 3600, 3600, 3600]);
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(u32::MAX), Duration::from_secs(3600));
    }
}
