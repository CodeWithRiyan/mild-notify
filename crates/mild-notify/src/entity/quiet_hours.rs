use sea_orm::entity::prelude::*;

/// A user's quiet hours (`notify_quiet_hours`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_quiet_hours")]
pub struct Model {
    /// The user.
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: Uuid,
    /// IANA name, e.g. `Asia/Jakarta`.
    pub time_zone: String,
    /// Local time quiet hours begin.
    pub starts_at: Time,
    /// Local time they end (may be before `starts_at`: crosses midnight).
    pub ends_at: Time,
    /// When they last changed.
    pub updated_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
