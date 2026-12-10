//! Decision: every message carries a caller-chosen idempotency key, and a
//! channel is never used twice for one key within an organization:
//! UNIQUE (organization_id, channel, idempotency_key). `send()` relies on
//! that index for `ON CONFLICT DO NOTHING`.
//!
//! Messages that already exist get the key `legacy:<message id>`, which is
//! unique and cannot clash with a key a caller would choose by accident.
//!
//! The column is NOT NULL. PostgreSQL can add it in place. SQLite cannot add
//! a NOT NULL column without a default, so it rebuilds the table: foreign keys
//! are switched off so dropping the old table does not cascade to the outbox
//! and deliveries, and they are checked before committing.

use sea_orm::{ConnectionTrait, DatabaseBackend, TransactionTrait};
use sea_orm_migration::{prelude::*, schema::*};

use super::support::{exec, exec_stmt, sqlite_foreign_key_check, sqlite_foreign_keys_enabled};

const UNIQUE_INDEX: &str = "idx_notify_messages_idempotency";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match db.get_database_backend() {
            DatabaseBackend::Sqlite => sqlite_up(db).await?,
            _ => {
                exec(
                    db,
                    "ALTER TABLE notify_messages ADD COLUMN idempotency_key varchar(255)",
                )
                .await?;
                exec(
                    db,
                    "UPDATE notify_messages SET idempotency_key = 'legacy:' || id::text",
                )
                .await?;
                exec(
                    db,
                    "ALTER TABLE notify_messages ALTER COLUMN idempotency_key SET NOT NULL",
                )
                .await?;
            }
        }
        manager
            .create_index(
                Index::create()
                    .name(UNIQUE_INDEX)
                    .table(Alias::new("notify_messages"))
                    .col(Alias::new("organization_id"))
                    .col(Alias::new("channel"))
                    .col(Alias::new("idempotency_key"))
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        manager
            .drop_index(
                Index::drop()
                    .name(UNIQUE_INDEX)
                    .table(Alias::new("notify_messages"))
                    .to_owned(),
            )
            .await?;
        exec(
            db,
            "ALTER TABLE notify_messages DROP COLUMN idempotency_key",
        )
        .await
    }
}

async fn sqlite_up(db: &SchemaManagerConnection<'_>) -> Result<(), DbErr> {
    // Must happen outside a transaction (SQLite ignores it inside one).
    exec(db, "PRAGMA foreign_keys = OFF").await?;
    let result = sqlite_rebuild(db).await;
    exec(db, "PRAGMA foreign_keys = ON").await?;
    result
}

async fn sqlite_rebuild(db: &SchemaManagerConnection<'_>) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    match sqlite_rebuild_in(&txn).await {
        Ok(()) => txn.commit().await,
        Err(e) => {
            txn.rollback().await?;
            Err(e)
        }
    }
}

async fn sqlite_rebuild_in(txn: &sea_orm::DatabaseTransaction) -> Result<(), DbErr> {
    if sqlite_foreign_keys_enabled(txn).await? {
        // Another pooled connection got the PRAGMA; dropping notify_messages
        // here would delete every outbox and delivery row.
        return Err(DbErr::Migration(
            "could not switch off SQLite foreign keys for the rebuild; \
             run migrations over a single connection"
                .into(),
        ));
    }
    let a = |c: &str| Alias::new(c);
    let new_table = Table::create()
        .table(a("notify_messages_new"))
        .col(pk_uuid(a("id")))
        .col(uuid(a("organization_id")))
        .col(uuid(a("unit_id")))
        .col(string_len(a("idempotency_key"), 255))
        .col(string_len(a("type"), 128))
        .col(text(a("recipient")))
        .col(string_len(a("channel"), 32))
        .col(string_len(a("locale"), 35))
        .col(json_binary(a("variables")))
        .col(string_len(a("status"), 32).default("pending"))
        .col(timestamp_with_time_zone(a("created_at")))
        .col(timestamp_with_time_zone(a("updated_at")))
        .to_owned();
    exec_stmt(txn, &new_table).await?;

    // ids are 16-byte blobs on SQLite; format them like PostgreSQL's uuid::text.
    let uuid_text = "lower(substr(hex(id), 1, 8) || '-' || substr(hex(id), 9, 4) || '-' || \
                     substr(hex(id), 13, 4) || '-' || substr(hex(id), 17, 4) || '-' || substr(hex(id), 21))";
    let cols = "id, organization_id, unit_id, type, recipient, channel, locale, variables, \
                status, created_at, updated_at";
    exec(
        txn,
        &format!(
            "INSERT INTO notify_messages_new ({cols}, idempotency_key) \
             SELECT {cols}, 'legacy:' || {uuid_text} FROM notify_messages"
        ),
    )
    .await?;
    exec(txn, "DROP TABLE notify_messages").await?;
    exec(
        txn,
        "ALTER TABLE notify_messages_new RENAME TO notify_messages",
    )
    .await?;
    exec(
        txn,
        "CREATE INDEX idx_notify_messages_tenant_created \
         ON notify_messages (organization_id, unit_id, created_at)",
    )
    .await?;
    exec(
        txn,
        "CREATE INDEX idx_notify_messages_status ON notify_messages (status)",
    )
    .await?;
    sqlite_foreign_key_check(txn).await
}
