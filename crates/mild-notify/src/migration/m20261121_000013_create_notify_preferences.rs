//! Decision: users choose what they receive: one row per user, channel and
//! notification type, enabled or not. `type = '*'` covers every type of the
//! channel; a row for a specific type wins over it. No row: enabled.
//!
//! Checked when a message is sent, before every delivery attempt, and when a
//! message is replayed. A message for a user who turned it off is not sent
//! and is recorded as `opted_out`.

use sea_orm_migration::{prelude::*, schema::*};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let a = |c: &str| Alias::new(c);
        manager
            .create_table(
                Table::create()
                    .table(a("notify_preferences"))
                    .col(pk_uuid(a("id")))
                    .col(uuid(a("user_id")))
                    .col(string_len(a("channel"), 32))
                    // A notification type, or '*' for all of the channel's types.
                    .col(string_len(a("type"), 128))
                    .col(boolean(a("enabled")))
                    .col(timestamp_with_time_zone(a("updated_at")))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_preferences_user_channel_type")
                    .table(a("notify_preferences"))
                    .col(a("user_id"))
                    .col(a("channel"))
                    .col(a("type"))
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("notify_preferences"))
                    .to_owned(),
            )
            .await
    }
}
