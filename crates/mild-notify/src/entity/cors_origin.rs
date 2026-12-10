use sea_orm::entity::prelude::*;

/// A browser origin allowed to call the inbox API (`notify_cors_origins`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_cors_origins")]
pub struct Model {
    /// Row id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// Normalized origin, e.g. `https://app.example.com`.
    #[sea_orm(unique)]
    pub origin: String,
    /// The organization it was added for, for your records; an allowed origin may call the API for any organization, the token decides what it sees.
    pub organization_id: Option<Uuid>,
    /// A note for operators.
    #[sea_orm(column_type = "Text", nullable)]
    pub note: Option<String>,
    /// When it was added.
    pub created_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
