use sea_orm_migration::{prelude::*, schema::*};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(NotifyMessages::Table)
                    .col(super::big_pk_auto(NotifyMessages::Id))
                    .col(string_len(NotifyMessages::OrganizationId, 64))
                    .col(string_len(NotifyMessages::UnitId, 64))
                    // Message type, e.g. "password_reset".
                    .col(string_len(NotifyMessages::Type, 128))
                    .col(text(NotifyMessages::Recipient))
                    // e.g. "email", "webhook".
                    .col(string_len(NotifyMessages::Channel, 32))
                    // BCP 47 tag, e.g. "en-US".
                    .col(string_len(NotifyMessages::Locale, 35))
                    .col(json_binary(NotifyMessages::Variables))
                    .col(string_len(NotifyMessages::Status, 32).default("pending"))
                    .col(timestamp_with_time_zone(NotifyMessages::CreatedAt))
                    .col(timestamp_with_time_zone(NotifyMessages::UpdatedAt))
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_notify_messages_tenant_created")
                    .table(NotifyMessages::Table)
                    .col(NotifyMessages::OrganizationId)
                    .col(NotifyMessages::UnitId)
                    .col(NotifyMessages::CreatedAt)
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_notify_messages_status")
                    .table(NotifyMessages::Table)
                    .col(NotifyMessages::Status)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(NotifyMessages::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
pub enum NotifyMessages {
    Table,
    Id,
    OrganizationId,
    UnitId,
    Type,
    Recipient,
    Channel,
    Locale,
    Variables,
    Status,
    CreatedAt,
    UpdatedAt,
}
