//! Decision: things that happen to a message that are not delivery attempts
//! are recorded too, so its trace is complete: a wait for the user's quiet
//! hours (`deferred`) and a replay (`replayed`), with what they decided.
//! Kept apart from `notify_deliveries`, which stays one row per provider
//! call (or per skip).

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
                    .table(a("notify_message_events"))
                    .col(pk_uuid(a("id")))
                    .col(uuid(a("message_id")))
                    // `deferred`, `replayed`.
                    .col(string_len(a("kind"), 32))
                    .col(text_null(a("detail")))
                    .col(timestamp_with_time_zone(a("at")))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_notify_message_events_message")
                            .from(a("notify_message_events"), a("message_id"))
                            .to(a("notify_messages"), a("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_message_events_message")
                    .table(a("notify_message_events"))
                    .col(a("message_id"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("notify_message_events"))
                    .to_owned(),
            )
            .await
    }
}
