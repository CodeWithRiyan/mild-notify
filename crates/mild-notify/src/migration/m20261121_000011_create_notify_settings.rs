//! Decision: settings shared by every instance (provider order, sender
//! addresses, timeouts, retention, ...) live in the database, so changing
//! one needs no redeploy: `mild-notify settings set <key> <value>`. The
//! environment keeps only secrets and what differs per instance
//! (`DATABASE_URL`, listen address, worker count). See `crate::settings`.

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
                    .table(a("notify_settings"))
                    .col(string_len(a("key"), 128).primary_key())
                    .col(text(a("value")))
                    .col(timestamp_with_time_zone(a("updated_at")))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("notify_settings"))
                    .to_owned(),
            )
            .await
    }
}
