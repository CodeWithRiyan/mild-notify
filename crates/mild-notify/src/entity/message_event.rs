use sea_orm::entity::prelude::*;

/// Something that happened to a message besides a delivery attempt (`notify_message_events`).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notify_message_events")]
pub struct Model {
    /// Row id.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    /// The message.
    pub message_id: Uuid,
    /// `deferred` (quiet hours) or `replayed`.
    pub kind: String,
    /// What was decided, e.g. `until 2026-11-22T00:00:00+00:00 (Asia/Jakarta)`.
    #[sea_orm(column_type = "Text", nullable)]
    pub detail: Option<String>,
    /// When it happened.
    pub at: DateTimeUtc,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// `kind` of a wait for the user's quiet hours.
pub const DEFERRED: &str = "deferred";
/// `kind` of a replay.
pub const REPLAYED: &str = "replayed";

/// Records an event.
pub async fn record(
    db: &impl sea_orm::ConnectionTrait,
    message_id: Uuid,
    kind: &str,
    detail: impl Into<String>,
    at: DateTimeUtc,
) -> Result<(), DbErr> {
    use sea_orm::ActiveValue::Set;
    Entity::insert(ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(message_id),
        kind: Set(kind.to_owned()),
        detail: Set(Some(detail.into())),
        at: Set(at),
    })
    .exec_without_returning(db)
    .await?;
    Ok(())
}
