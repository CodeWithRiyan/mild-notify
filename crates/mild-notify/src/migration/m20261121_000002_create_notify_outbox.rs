use sea_orm_migration::{prelude::*, schema::*};

use super::NotifyMessages;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(NotifyOutbox::Table)
                    .col(super::big_pk_auto(NotifyOutbox::Id))
                    // One pending outbox entry per message; retries bump `attempt`.
                    .col(big_integer(NotifyOutbox::MessageId).unique_key())
                    .col(integer(NotifyOutbox::Attempt).default(0))
                    // Earliest time a worker may pick the entry up.
                    .col(timestamp_with_time_zone(NotifyOutbox::NextAt))
                    // Set while a worker holds the entry; expired leases can be re-taken.
                    .col(timestamp_with_time_zone_null(NotifyOutbox::LeaseUntil))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_notify_outbox_message")
                            .from(NotifyOutbox::Table, NotifyOutbox::MessageId)
                            .to(NotifyMessages::Table, NotifyMessages::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_notify_outbox_next_at")
                    .table(NotifyOutbox::Table)
                    .col(NotifyOutbox::NextAt)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(NotifyOutbox::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
pub enum NotifyOutbox {
    Table,
    Id,
    MessageId,
    Attempt,
    NextAt,
    LeaseUntil,
}
