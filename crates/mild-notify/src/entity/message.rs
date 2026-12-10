use sea_orm::entity::prelude::*;

use super::{Channel, MessageStatus};

/// A notification (`notify_messages`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_messages")]
pub struct Model {
    /// Message id (UUID v7, so ids sort by creation).
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The organization (tenant) it belongs to.
    pub organization_id: Uuid,
    /// The unit of the organization it belongs to.
    pub unit_id: Uuid,
    /// The caller's key; unique per organization and channel.
    pub idempotency_key: String,
    /// The message type, e.g. `password_reset` (column `type`).
    #[sea_orm(column_name = "type")]
    pub kind: String,
    /// Email address, phone number or user id; masked once retention deleted the body.
    #[sea_orm(column_type = "Text")]
    pub recipient: String,
    /// How it is delivered.
    pub channel: Channel,
    /// The locale the caller asked for, e.g. `id-ID`.
    pub locale: String,
    /// Plaintext variables: only on rows written before bodies were
    /// encrypted, until the server encrypts them. Use `crate::crypto::body`.
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub variables: Option<Json>,
    /// Where the message is.
    pub status: MessageStatus,
    /// When `send()` stored it.
    pub created_at: DateTimeUtc,
    /// When its status last changed.
    pub updated_at: DateTimeUtc,
    /// The user the message is for, if known (preferences, quiet hours).
    pub user_id: Option<Uuid>,
    /// The variables, encrypted (`crate::crypto`).
    #[sea_orm(column_type = "Blob", nullable)]
    pub body: Option<Vec<u8>>,
    /// When retention deleted the body.
    pub body_deleted_at: Option<DateTimeUtc>,
    /// Keyed hash of the normalized recipient, for finding messages by
    /// recipient after retention masked it (`crate::crypto::BodyCipher::recipient_hash`).
    pub recipient_hash: Option<String>,
}

/// Relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    /// Its outbox row, while it is queued.
    #[sea_orm(has_one = "super::outbox::Entity")]
    Outbox,
    /// Its deliveries.
    #[sea_orm(has_many = "super::delivery::Entity")]
    Deliveries,
}

impl Related<super::outbox::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Outbox.def()
    }
}

impl Related<super::delivery::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Deliveries.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
