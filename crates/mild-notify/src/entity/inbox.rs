use sea_orm::entity::prelude::*;

/// An in-app inbox item (`notify_inbox`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_inbox")]
pub struct Model {
    /// Item id (UUID v7: ids sort by arrival; also the stream's event id).
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The user it is for.
    pub user_id: Uuid,
    /// The message it shows.
    pub message_id: Uuid,
    /// When the user marked it read.
    pub read_at: Option<DateTimeUtc>,
    /// When it arrived.
    pub created_at: DateTimeUtc,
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
