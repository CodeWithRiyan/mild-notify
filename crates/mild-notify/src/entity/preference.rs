use sea_orm::entity::prelude::*;

use super::Channel;

/// A user's choice for one channel and type (`notify_preferences`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_preferences")]
pub struct Model {
    /// Row id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The user.
    pub user_id: Uuid,
    /// The channel.
    pub channel: Channel,
    /// A notification type, or `*` for every type of the channel.
    #[sea_orm(column_name = "type")]
    pub kind: String,
    /// Whether they want it.
    pub enabled: bool,
    /// When it last changed.
    pub updated_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
