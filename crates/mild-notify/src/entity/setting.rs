use sea_orm::entity::prelude::*;

/// A stored shared setting (`notify_settings`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_settings")]
pub struct Model {
    /// The key, e.g. `providers.email`.
    #[sea_orm(primary_key, auto_increment = false)]
    pub key: String,
    /// The value, checked when stored.
    #[sea_orm(column_type = "Text")]
    pub value: String,
    /// When it last changed.
    pub updated_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
