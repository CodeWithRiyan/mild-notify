use sea_orm::entity::prelude::*;

/// A message still to deliver (`notify_outbox`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_outbox")]
pub struct Model {
    /// Row id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The message.
    #[sea_orm(unique)]
    pub message_id: Uuid,
    /// Failed attempts so far.
    pub attempt: i32,
    /// When it is due.
    pub next_at: DateTimeUtc,
    /// While a worker holds it: until when.
    pub lease_until: Option<DateTimeUtc>,
    /// The holding worker's proof of ownership.
    pub lease_token: Option<Uuid>,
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
