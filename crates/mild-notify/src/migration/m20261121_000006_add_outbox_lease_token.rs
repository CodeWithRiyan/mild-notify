//! Decision: a claim is identified by a token, not only by `lease_until`.
//!
//! Every claim writes a new random `lease_token`. A worker can finish or
//! reschedule a row only while the row still has its token. If its lease
//! expired and another worker took the row over, the first worker's result is
//! not recorded. (Comparing `lease_until` timestamps instead would depend on
//! each database's timestamp precision.)
//!
//! Existing rows get NULL, meaning "not claimed", the same as an expired lease.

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
                    .table(Alias::new("notify_outbox"))
                    .add_column(uuid_null(Alias::new("lease_token")))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        exec(
            manager.get_connection(),
            "ALTER TABLE notify_outbox DROP COLUMN lease_token",
        )
        .await
    }
}
