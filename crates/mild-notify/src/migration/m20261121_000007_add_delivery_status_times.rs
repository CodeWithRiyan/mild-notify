//! Decision: provider status reports (WhatsApp webhooks now, Resend later) are
//! written onto the delivery row, so `notify_deliveries` records how far a
//! delivery got: `sent` -> `delivered` -> `read`, or `failed`.
//!
//! `status` is text, so the new values `delivered` and `read` need no schema
//! change. This migration adds when they happened; `failed` already has
//! `error` and `error_at`. Existing rows get NULL: no report received yet.

use sea_orm_migration::{prelude::*, schema::*};

use super::support::exec;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // One column per statement: SQLite's ALTER TABLE adds one at a time.
        for column in ["delivered_at", "read_at"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("notify_deliveries"))
                        .add_column(timestamp_with_time_zone_null(Alias::new(column)))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for column in ["read_at", "delivered_at"] {
            exec(
                db,
                &format!("ALTER TABLE notify_deliveries DROP COLUMN {column}"),
            )
            .await?;
        }
        Ok(())
    }
}
