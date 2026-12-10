//! Sending a message again.

use chrono::Utc;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
    TransactionTrait,
};
use uuid::Uuid;

use crate::entity::{MessageStatus, message, message_event, outbox};
use crate::gate;

/// What [`replay`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayOutcome {
    /// Back in the outbox; a worker sends it (after the user's quiet hours).
    Enqueued,
    /// The recipient is suppressed now: recorded, not enqueued.
    Suppressed {
        /// Why, as recorded.
        reason: String,
    },
    /// The user turned it off now: recorded, not enqueued.
    OptedOut {
        /// Which preference, as recorded.
        reason: String,
    },
}

/// Why a message was not replayed.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// No such message.
    #[error("no message {0}")]
    NotFound(Uuid),
    #[error(
        "message {id} is {status:?}; only failed, suppressed or opted-out messages can be replayed"
    )]
    /// Only `failed`, `suppressed` or `opted_out` messages can be replayed.
    NotReplayable {
        /// The message.
        id: Uuid,
        /// Its status now.
        status: MessageStatus,
    },
    /// Retention deleted its body; there is nothing to send.
    #[error("message {0} cannot be replayed: its body was deleted by retention")]
    BodyDeleted(Uuid),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] DbErr),
}

/// Sends a failed (or suppressed, or opted-out) message again, with the same
/// id and idempotency key, after checking the *current* suppression list and
/// the user's *current* preferences. Quiet hours apply when the worker picks
/// it up. A sent or still pending message is refused, so a replay never
/// sends twice.
pub async fn replay<C>(db: &C, message_id: Uuid) -> Result<ReplayOutcome, ReplayError>
where
    C: ConnectionTrait + TransactionTrait,
{
    let now = crate::db_time(Utc::now());
    let txn = db.begin().await?;
    let m = message::Entity::find_by_id(message_id)
        .one(&txn)
        .await?
        .ok_or(ReplayError::NotFound(message_id))?;
    if !matches!(
        m.status,
        MessageStatus::Failed | MessageStatus::Suppressed | MessageStatus::OptedOut
    ) {
        return Err(ReplayError::NotReplayable {
            id: m.id,
            status: m.status,
        });
    }
    if m.body_deleted_at.is_some() || (m.body.is_none() && m.variables.is_none()) {
        return Err(ReplayError::BodyDeleted(m.id));
    }

    if let Some(blocked) = gate::check(&txn, m.channel, &m.recipient, m.user_id, &m.kind).await? {
        set_status(&txn, m.id, m.status, blocked.message_status(), now).await?;
        gate::record(&txn, m.id, &blocked, now).await?;
        message_event::record(&txn, m.id, message_event::REPLAYED, "refused", now).await?;
        txn.commit().await?;
        tracing::info!(%message_id, reason = blocked.reason(), "replay refused");
        let reason = blocked.reason().to_owned();
        return Ok(match blocked {
            gate::Blocked::Suppressed(_) => ReplayOutcome::Suppressed { reason },
            gate::Blocked::OptedOut(_) => ReplayOutcome::OptedOut { reason },
        });
    }

    // Only from the status we read: a concurrent replay of the same message
    // finds nothing to change and enqueues nothing.
    if !set_status(&txn, m.id, m.status, MessageStatus::Pending, now).await? {
        return Err(ReplayError::NotReplayable {
            id: m.id,
            status: MessageStatus::Pending,
        });
    }
    outbox::Entity::insert(outbox::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(m.id),
        attempt: Set(0),
        next_at: Set(now),
        lease_until: Set(None),
        lease_token: Set(None),
    })
    .on_conflict(
        OnConflict::column(outbox::Column::MessageId)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(&txn)
    .await?;
    message_event::record(
        &txn,
        m.id,
        message_event::REPLAYED,
        format!(
            "queued again (was {})",
            crate::trace::message_status_name(m.status)
        ),
        now,
    )
    .await?;
    txn.commit().await?;
    tracing::info!(%message_id, "message replayed");
    Ok(ReplayOutcome::Enqueued)
}

async fn set_status(
    txn: &impl ConnectionTrait,
    id: Uuid,
    from: MessageStatus,
    to: MessageStatus,
    now: chrono::DateTime<Utc>,
) -> Result<bool, DbErr> {
    Ok(message::Entity::update_many()
        .col_expr(message::Column::Status, Expr::value(to))
        .col_expr(message::Column::UpdatedAt, Expr::value(now))
        .filter(message::Column::Id.eq(id))
        .filter(message::Column::Status.eq(from))
        .exec(txn)
        .await?
        .rows_affected
        == 1)
}
