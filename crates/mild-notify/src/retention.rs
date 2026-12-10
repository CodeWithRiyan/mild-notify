//! Deletes message bodies after a retention period, and masks WhatsApp
//! numbers on those messages (`+62*******7890`). The message and its
//! delivery records stay, so the history (which type, when, every attempt,
//! which provider, how it ended) survives without the personal content.
//! Messages stay findable by recipient through `recipient_hash`.
//!
//! The period is the `retention.days` setting (default 30). Messages still
//! waiting to be sent keep their body. The server runs this every hour, and
//! `mild-notify retention run` runs it by hand.

use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect};
use uuid::Uuid;

use crate::crypto::BodyCipher;
use crate::entity::{Channel, MessageStatus, message};
use crate::mask;

/// Days bodies are kept unless `retention.days` says otherwise.
pub const DEFAULT_DAYS: u32 = 30;
/// How often the server runs it.
pub const INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const BATCH: u64 = 1000;

/// Deletes the bodies of messages created more than `days` ago and masks
/// their phone numbers; returns how many messages. Idempotent, safe on
/// several instances at once. `cipher` fills in a missing recipient hash
/// before the number is masked.
pub async fn run(
    db: &impl ConnectionTrait,
    cipher: &BodyCipher,
    days: u32,
    now: DateTime<Utc>,
) -> Result<u64, DbErr> {
    let cutoff = crate::db_time(now - Duration::days(days.into()));
    let now = crate::db_time(now);
    let mut done = 0;
    loop {
        let rows: Vec<(Uuid, Channel, String, Option<String>)> = message::Entity::find()
            .select_only()
            .column(message::Column::Id)
            .column(message::Column::Channel)
            .column(message::Column::Recipient)
            .column(message::Column::RecipientHash)
            .filter(message::Column::CreatedAt.lt(cutoff))
            .filter(message::Column::BodyDeletedAt.is_null())
            .filter(message::Column::Status.ne(MessageStatus::Pending))
            .limit(BATCH)
            .into_tuple()
            .all(db)
            .await?;
        if rows.is_empty() {
            break;
        }
        for (id, channel, recipient, hash) in rows {
            let hash = hash.unwrap_or_else(|| cipher.recipient_hash(channel, &recipient));
            done += message::Entity::update_many()
                .col_expr(message::Column::Body, Expr::value(Option::<Vec<u8>>::None))
                .col_expr(
                    message::Column::Variables,
                    Expr::value(Option::<serde_json::Value>::None),
                )
                .col_expr(message::Column::BodyDeletedAt, Expr::value(now))
                .col_expr(message::Column::RecipientHash, Expr::value(hash))
                .col_expr(
                    message::Column::Recipient,
                    Expr::value(mask::recipient(channel, &recipient)),
                )
                .filter(message::Column::Id.eq(id))
                .filter(message::Column::Status.ne(MessageStatus::Pending))
                .exec(db)
                .await?
                .rows_affected;
        }
    }
    if done > 0 {
        tracing::info!(
            messages = done,
            days,
            "retention deleted bodies and masked numbers"
        );
    }
    Ok(done)
}
