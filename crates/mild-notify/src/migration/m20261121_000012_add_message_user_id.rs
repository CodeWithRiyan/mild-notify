//! Decision: a message can name the user it is for (`user_id`, optional).
//!
//! Preferences and quiet hours belong to users, but email and WhatsApp
//! recipients are addresses. The caller says which user an address belongs
//! to (`Notification::user`); inbox messages are for their recipient. Stored
//! on the message so a later replay can check the user's current
//! preferences. NULL: not a known user (no preferences apply).

use sea_orm_migration::{prelude::*, schema::*};

use super::support::exec;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("notify_messages"))
                    .add_column(uuid_null(Alias::new("user_id")))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_messages_user")
                    .table(Alias::new("notify_messages"))
                    .col(Alias::new("user_id"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("idx_notify_messages_user")
                    .table(Alias::new("notify_messages"))
                    .to_owned(),
            )
            .await?;
        exec(
            manager.get_connection(),
            "ALTER TABLE notify_messages DROP COLUMN user_id",
        )
        .await
    }
}
