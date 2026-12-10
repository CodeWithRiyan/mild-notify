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
                    .table(NotifyDeliveries::Table)
                    .col(super::big_pk_auto(NotifyDeliveries::Id))
                    .col(big_integer(NotifyDeliveries::MessageId))
                    // e.g. "smtp", "webhook".
                    .col(string_len(NotifyDeliveries::Provider, 64))
                    // The provider's own id, known once the provider accepted the message.
                    .col(string_len_null(NotifyDeliveries::ProviderMessageId, 255))
                    .col(string_len(NotifyDeliveries::Status, 32))
                    .col(text_null(NotifyDeliveries::Error))
                    .col(timestamp_with_time_zone_null(NotifyDeliveries::ErrorAt))
                    .col(timestamp_with_time_zone(NotifyDeliveries::CreatedAt))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_notify_deliveries_message")
                            .from(NotifyDeliveries::Table, NotifyDeliveries::MessageId)
                            .to(NotifyMessages::Table, NotifyMessages::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_notify_deliveries_message")
                    .table(NotifyDeliveries::Table)
                    .col(NotifyDeliveries::MessageId)
                    .to_owned(),
            )
            .await?;

        // Provider callbacks (bounces, delivery receipts) look deliveries up by this pair.
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_deliveries_provider_message")
                    .table(NotifyDeliveries::Table)
                    .col(NotifyDeliveries::Provider)
                    .col(NotifyDeliveries::ProviderMessageId)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(NotifyDeliveries::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
pub enum NotifyDeliveries {
    Table,
    Id,
    MessageId,
    Provider,
    ProviderMessageId,
    Status,
    Error,
    ErrorAt,
    CreatedAt,
}
