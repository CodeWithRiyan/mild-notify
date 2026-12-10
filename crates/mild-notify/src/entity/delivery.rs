use sea_orm::entity::prelude::*;

use super::DeliveryStatus;

/// One provider call for a message, or one skipped delivery (`notify_deliveries`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_deliveries")]
pub struct Model {
    /// Row id (UUID v7, so ids sort by time).
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The message delivered.
    pub message_id: Uuid,
    /// Provider name (`file`, `resend`, `smtp`, `whatsapp`, `inbox`, yours), or `suppression` / `preferences` for a skipped delivery.
    pub provider: String,
    /// The provider's id for the message (Resend email id, WhatsApp `wamid`, file name); status webhooks find the delivery by it.
    pub provider_message_id: Option<String>,
    /// Where the delivery is: accepted, delivered, read, failed, or skipped.
    pub status: DeliveryStatus,
    /// What went wrong, or why it was skipped. Phone numbers masked.
    #[sea_orm(column_type = "Text", nullable)]
    pub error: Option<String>,
    /// When the provider reported the failure (webhooks).
    pub error_at: Option<DateTimeUtc>,
    /// When the call was made.
    pub created_at: DateTimeUtc,
    /// When the provider reported it delivered.
    pub delivered_at: Option<DateTimeUtc>,
    /// When the provider reported it read.
    pub read_at: Option<DateTimeUtc>,
    /// Which worker attempt this row belongs to (1, 2, ...); failover rows
    /// of one attempt share it. `None`: no provider was called.
    pub attempt: Option<i32>,
    /// The provider's raw answer, clipped, phone numbers masked.
    #[sea_orm(column_type = "Text", nullable)]
    pub provider_response: Option<String>,
}

/// Relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::message::Entity",
        from = "Column::MessageId",
        to = "super::message::Column::Id",
        on_delete = "Cascade"
    )]
    /// The message.
    Message,
}

impl Related<super::message::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Message.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
