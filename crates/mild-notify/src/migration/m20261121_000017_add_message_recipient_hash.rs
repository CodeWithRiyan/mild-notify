//! Decision: messages can be found by recipient after retention, without
//! keeping the recipient readable.
//!
//! Retention masks WhatsApp numbers on old messages (`+62*******7890`), so
//! `recipient` can no longer be searched. `recipient_hash` is a keyed hash
//! (HMAC-SHA256) of the normalized address, keyed from the encryption key:
//! equal addresses match however they were written, and a phone number
//! cannot be recovered by hashing every possible number without the key.
//! Rows written before this migration get theirs from the server's hourly
//! housekeeping.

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
                    .add_column(string_len_null(Alias::new("recipient_hash"), 64))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_messages_recipient_hash")
                    .table(Alias::new("notify_messages"))
                    .col(Alias::new("recipient_hash"))
                    .col(Alias::new("created_at"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("idx_notify_messages_recipient_hash")
                    .table(Alias::new("notify_messages"))
                    .to_owned(),
            )
            .await?;
        exec(
            manager.get_connection(),
            "ALTER TABLE notify_messages DROP COLUMN recipient_hash",
        )
        .await
    }
}
