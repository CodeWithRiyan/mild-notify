//! Whether a message may go out now: the suppression list first, then the
//! user's preferences. `send()`, the worker (before every attempt) and
//! `replay()` all ask here, so they always agree.

use chrono::{DateTime, Utc};
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr, EntityTrait};
use uuid::Uuid;

use crate::entity::{Channel, DeliveryStatus, MessageStatus, delivery};

/// `notify_deliveries.provider` of deliveries skipped because the recipient
/// is suppressed (no provider was called).
pub const SUPPRESSION: &str = "suppression";
/// `notify_deliveries.provider` of deliveries skipped by a user preference.
pub const PREFERENCES: &str = "preferences";

/// Why a message is not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// On the suppression list; the text says why and since when.
    Suppressed(String),
    /// The user turned this channel or type off.
    OptedOut(String),
}

impl Blocked {
    /// Why, as recorded in the delivery log.
    pub fn reason(&self) -> &str {
        match self {
            Blocked::Suppressed(r) | Blocked::OptedOut(r) => r,
        }
    }

    /// The status the message gets.
    pub fn message_status(&self) -> MessageStatus {
        match self {
            Blocked::Suppressed(_) => MessageStatus::Suppressed,
            Blocked::OptedOut(_) => MessageStatus::OptedOut,
        }
    }

    fn delivery(&self) -> (DeliveryStatus, &'static str) {
        match self {
            Blocked::Suppressed(_) => (DeliveryStatus::Suppressed, SUPPRESSION),
            Blocked::OptedOut(_) => (DeliveryStatus::OptedOut, PREFERENCES),
        }
    }
}

/// Checks the suppression list for `recipient` and `user`'s preferences
/// for `kind` on `channel`.
pub async fn check(
    db: &impl ConnectionTrait,
    channel: Channel,
    recipient: &str,
    user: Option<Uuid>,
    kind: &str,
) -> Result<Option<Blocked>, DbErr> {
    if let Some(entry) = crate::suppression::find(db, channel, recipient).await? {
        return Ok(Some(Blocked::Suppressed(crate::suppression::describe(
            &entry,
        ))));
    }
    if let Some(user) = user
        && let Some(reason) = crate::preferences::opted_out(db, user, channel, kind).await?
    {
        return Ok(Some(Blocked::OptedOut(reason)));
    }
    Ok(None)
}

/// Records in the delivery log that the message was not sent, and why.
pub async fn record(
    db: &impl ConnectionTrait,
    message_id: Uuid,
    blocked: &Blocked,
    now: DateTime<Utc>,
) -> Result<(), DbErr> {
    let (status, provider) = blocked.delivery();
    delivery::Entity::insert(delivery::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(message_id),
        provider: Set(provider.to_owned()),
        provider_message_id: Set(None),
        status: Set(status),
        error: Set(Some(blocked.reason().to_owned())),
        error_at: Set(Some(now)),
        created_at: Set(now),
        delivered_at: Set(None),
        read_at: Set(None),
        attempt: Set(None),
        provider_response: Set(None),
    })
    .exec_without_returning(db)
    .await?;
    Ok(())
}
