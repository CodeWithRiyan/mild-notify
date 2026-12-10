//! Decision: in-app notifications. `notify_inbox` links a user to a message
//! (channel `inbox`) and records when the user read it.
//!
//! The organization and unit come from the message, not from this table:
//! every inbox query joins `notify_messages` and filters on the user's
//! organization and unit, so a user only ever sees messages of their own
//! organization and unit. Ids are UUIDv7, so `id` order is arrival order
//! (used for paging and for resuming a live stream).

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
                    .table(a("notify_inbox"))
                    .col(pk_uuid(a("id")))
                    .col(uuid(a("user_id")))
                    .col(uuid(a("message_id")))
                    .col(timestamp_with_time_zone_null(a("read_at")))
                    .col(timestamp_with_time_zone(a("created_at")))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_notify_inbox_message")
                            .from(a("notify_inbox"), a("message_id"))
                            .to(a("notify_messages"), a("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        // A message is in a user's inbox at most once; also the ON CONFLICT
        // target that makes redelivery harmless.
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_inbox_user_message")
                    .table(a("notify_inbox"))
                    .col(a("user_id"))
                    .col(a("message_id"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        // Listing newest first, and counting unread.
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_inbox_user_read")
                    .table(a("notify_inbox"))
                    .col(a("user_id"))
                    .col(a("read_at"))
                    .col(a("id"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new("notify_inbox")).to_owned())
            .await
    }
}
