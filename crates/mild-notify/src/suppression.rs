//! The suppression list: addresses never sent to on a channel until removed.
//!
//! Entries come from provider webhooks (hard bounces, spam complaints) and
//! from people (`mild-notify suppressions add|remove`). `send()` checks the
//! list before enqueueing, and the worker checks again before every delivery
//! attempt (an address can be suppressed while its message waits).

use chrono::{DateTime, Utc};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait,
};
use uuid::Uuid;

use crate::entity::{Channel, suppression};

pub use crate::entity::suppression::Model as Suppression;

/// `reason`: the provider reported a permanent bounce.
pub const HARD_BOUNCE: &str = "hard_bounce";
/// `reason`: the recipient marked a message as spam.
pub const COMPLAINT: &str = "complaint";
/// `reason`: added by a person.
pub const MANUAL: &str = "manual";

/// The form addresses are stored and compared in, or `None` if `address`
/// is not a valid address for `channel`:
/// - email: the bare address, lowercased (`"Ada" <Ada@Example.com>` -> `ada@example.com`)
/// - WhatsApp: digits only (`+62 812-3456-7890` -> `6281234567890`)
/// - inbox: the user id, lowercased
pub fn normalize(channel: Channel, address: &str) -> Option<String> {
    match channel {
        Channel::Email => address
            .parse::<lettre::message::Mailbox>()
            .ok()
            .map(|m| m.email.to_string().to_lowercase()),
        Channel::WhatsApp => crate::provider::whatsapp_number(address),
        Channel::Inbox => Uuid::parse_str(address.trim()).ok().map(|u| u.to_string()),
    }
}

/// The entry for `address`, if it is suppressed on `channel`.
pub async fn find(
    db: &impl ConnectionTrait,
    channel: Channel,
    address: &str,
) -> Result<Option<Suppression>, DbErr> {
    let Some(address) = normalize(channel, address) else {
        return Ok(None);
    };
    suppression::Entity::find()
        .filter(suppression::Column::Channel.eq(channel))
        .filter(suppression::Column::Address.eq(address))
        .one(db)
        .await
}

/// Why a delivery was skipped, for the delivery log.
pub fn describe(s: &Suppression) -> String {
    let mut text = format!(
        "suppressed: {} (source {}, since {})",
        s.reason,
        s.source,
        s.suppressed_at.to_rfc3339()
    );
    if let Some(detail) = &s.detail {
        text.push_str(&format!(": {detail}"));
    }
    text
}

/// An address that is not valid for its channel.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{address:?} is not a valid {channel} address")]
pub struct InvalidAddress {
    /// The channel.
    pub channel: Channel,
    /// The address as given.
    pub address: String,
}

/// Adds `address` to the list. An address already on it keeps its first
/// entry; returns whether it was added now.
pub async fn add(
    db: &impl ConnectionTrait,
    channel: Channel,
    address: &str,
    reason: &str,
    source: &str,
    detail: Option<&str>,
    at: DateTime<Utc>,
) -> Result<Result<bool, InvalidAddress>, DbErr> {
    let Some(normalized) = normalize(channel, address) else {
        return Ok(Err(InvalidAddress {
            channel,
            address: address.to_owned(),
        }));
    };
    let insert = suppression::Entity::insert(suppression::ActiveModel {
        id: Set(Uuid::now_v7()),
        channel: Set(channel),
        address: Set(normalized.clone()),
        reason: Set(reason.to_owned()),
        source: Set(source.to_owned()),
        detail: Set(detail.map(str::to_owned)),
        suppressed_at: Set(crate::db_time(at)),
    })
    .on_conflict(
        OnConflict::columns([suppression::Column::Channel, suppression::Column::Address])
            .do_nothing()
            .to_owned(),
    )
    .build(db.get_database_backend());
    let added = db.execute(insert).await?.rows_affected() == 1;
    if added {
        tracing::warn!(%channel, address = normalized, reason, source, "address suppressed");
    }
    Ok(Ok(added))
}

/// Takes `address` off the list; returns whether it was on it.
pub async fn remove(
    db: &impl ConnectionTrait,
    channel: Channel,
    address: &str,
) -> Result<bool, DbErr> {
    let Some(address) = normalize(channel, address) else {
        return Ok(false);
    };
    let removed = suppression::Entity::delete_many()
        .filter(suppression::Column::Channel.eq(channel))
        .filter(suppression::Column::Address.eq(&address))
        .exec(db)
        .await?
        .rows_affected
        > 0;
    if removed {
        tracing::info!(%channel, address, "address removed from the suppression list");
    }
    Ok(removed)
}

/// Entries, newest first.
pub async fn list(
    db: &impl ConnectionTrait,
    channel: Option<Channel>,
    limit: u64,
) -> Result<Vec<Suppression>, DbErr> {
    let mut q = suppression::Entity::find();
    if let Some(channel) = channel {
        q = q.filter(suppression::Column::Channel.eq(channel));
    }
    q.order_by_desc(suppression::Column::Id)
        .limit(limit)
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_normalized_per_channel() {
        assert_eq!(
            normalize(Channel::Email, r#""Ada" <Ada@Example.COM>"#).as_deref(),
            Some("ada@example.com")
        );
        assert_eq!(
            normalize(Channel::Email, " ada@example.com ").as_deref(),
            Some("ada@example.com")
        );
        assert_eq!(normalize(Channel::Email, "not an address"), None);
        assert_eq!(
            normalize(Channel::WhatsApp, "+62 812-3456-7890").as_deref(),
            Some("6281234567890")
        );
        let id = Uuid::now_v7();
        assert_eq!(
            normalize(Channel::Inbox, &id.to_string().to_uppercase()),
            Some(id.to_string())
        );
    }
}
