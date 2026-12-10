use sea_orm::entity::prelude::*;

use super::Channel;

/// An address that is never sent to (`notify_suppressions`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_suppressions")]
pub struct Model {
    /// Row id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The channel of the address.
    pub channel: Channel,
    /// Normalized, see `suppression::normalize`.
    pub address: String,
    /// Why: `hard_bounce`, `complaint` or `manual`.
    pub reason: String,
    /// Who added it: `resend` (webhooks), `cli` (`mild-notify suppressions add`), or what your code passed to `suppression::add`.
    pub source: String,
    /// What the provider said, or the operator's note.
    #[sea_orm(column_type = "Text", nullable)]
    pub detail: Option<String>,
    /// When it was added.
    pub suppressed_at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
