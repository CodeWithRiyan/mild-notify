//! Decision: every row of the delivery log says which attempt it belongs to
//! and what the provider answered, so one message can be traced from send
//! through every attempt to its final status.
//!
//! - `attempt`: 1 for the first worker attempt, 2 for the next, and so on,
//!   continuing after a replay. Providers tried in turn within one attempt
//!   (failover) share its number. NULL for rows no provider call produced
//!   (suppressed, opted out).
//! - `provider_response`: the provider's raw answer (HTTP status and body,
//!   SMTP reply), clipped, with phone numbers masked. `error` stays our
//!   reading of it.

use sea_orm_migration::{prelude::*, schema::*};

use super::support::exec;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in [
            integer_null(Alias::new("attempt")),
            text_null(Alias::new("provider_response")),
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("notify_deliveries"))
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        exec(
            db,
            "ALTER TABLE notify_deliveries DROP COLUMN provider_response",
        )
        .await?;
        exec(db, "ALTER TABLE notify_deliveries DROP COLUMN attempt").await
    }
}
