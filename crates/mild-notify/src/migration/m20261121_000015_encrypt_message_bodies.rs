//! Decision: message bodies (the template variables: names, order numbers,
//! links...) are stored encrypted with AES-256-GCM, under a key that only
//! the environment holds (`MILD_ENCRYPTION_KEY`), and are deleted after a
//! retention period while the message and delivery records stay.
//!
//! - `body`: the ciphertext (see `crate::crypto`). New messages write only this.
//! - `variables` becomes nullable: NULL once a body is encrypted or deleted.
//!   Rows written before this migration keep their plaintext until the
//!   server encrypts them (it does at startup and with every retention run).
//! - `body_deleted_at`: when retention deleted the body.
//!
//! PostgreSQL changes the columns in place. SQLite cannot drop NOT NULL, so
//! it rebuilds the table (foreign keys off, one transaction, checked before
//! commit), as in 000005.
//!
//! Going down is refused while any body is encrypted or deleted: the
//! migration has no key, so the plaintext cannot be restored.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
use sea_orm_migration::{prelude::*, schema::*};

use super::support::{exec, exec_stmt, sqlite_foreign_key_check, sqlite_foreign_keys_enabled};

#[derive(DeriveMigrationName)]
pub struct Migration;

const COLUMNS: &str = "id, organization_id, unit_id, idempotency_key, type, recipient, channel, \
                       locale, variables, status, created_at, updated_at, user_id";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        match db.get_database_backend() {
            DatabaseBackend::Sqlite => sqlite_rebuild(db, true).await,
            _ => {
                exec(db, "ALTER TABLE notify_messages ADD COLUMN body bytea").await?;
                exec(db, "ALTER TABLE notify_messages ADD COLUMN body_deleted_at timestamp with time zone").await?;
                exec(
                    db,
                    "ALTER TABLE notify_messages ALTER COLUMN variables DROP NOT NULL",
                )
                .await
            }
        }
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let row = db
            .query_one(Statement::from_string(
                db.get_database_backend(),
                "SELECT COUNT(*) AS n FROM notify_messages WHERE body IS NOT NULL OR variables IS NULL",
            ))
            .await?
            .expect("count");
        let n: i64 = row.try_get("", "n")?;
        if n > 0 {
            return Err(DbErr::Migration(format!(
                "{n} message(s) have encrypted or deleted bodies; going below migration 000015 \
                 would lose them. Nothing was changed."
            )));
        }
        match db.get_database_backend() {
            DatabaseBackend::Sqlite => sqlite_rebuild(db, false).await,
            _ => {
                exec(
                    db,
                    "ALTER TABLE notify_messages ALTER COLUMN variables SET NOT NULL",
                )
                .await?;
                exec(
                    db,
                    "ALTER TABLE notify_messages DROP COLUMN body_deleted_at",
                )
                .await?;
                exec(db, "ALTER TABLE notify_messages DROP COLUMN body").await
            }
        }
    }
}

/// The messages table as it is after (`encrypted`) or before this migration.
fn messages_table(encrypted: bool) -> TableCreateStatement {
    let a = |c: &str| Alias::new(c);
    let mut t = Table::create();
    t.table(a("notify_messages_new"))
        .col(pk_uuid(a("id")))
        .col(uuid(a("organization_id")))
        .col(uuid(a("unit_id")))
        .col(string_len(a("idempotency_key"), 255))
        .col(string_len(a("type"), 128))
        .col(text(a("recipient")))
        .col(string_len(a("channel"), 32))
        .col(string_len(a("locale"), 35));
    if encrypted {
        t.col(json_binary_null(a("variables")));
    } else {
        t.col(json_binary(a("variables")));
    }
    t.col(string_len(a("status"), 32).default("pending"))
        .col(timestamp_with_time_zone(a("created_at")))
        .col(timestamp_with_time_zone(a("updated_at")))
        .col(uuid_null(a("user_id")));
    if encrypted {
        t.col(blob_null(a("body")))
            .col(timestamp_with_time_zone_null(a("body_deleted_at")));
    }
    t.to_owned()
}

async fn sqlite_rebuild(db: &SchemaManagerConnection<'_>, encrypted: bool) -> Result<(), DbErr> {
    // Outside a transaction: SQLite ignores it inside one.
    exec(db, "PRAGMA foreign_keys = OFF").await?;
    let txn = db.begin().await?;
    let result = async {
        if sqlite_foreign_keys_enabled(&txn).await? {
            return Err(DbErr::Migration(
                "could not switch off SQLite foreign keys for the rebuild; \
                 run migrations over a single connection"
                    .into(),
            ));
        }
        exec_stmt(&txn, &messages_table(encrypted)).await?;
        exec(
            &txn,
            &format!("INSERT INTO notify_messages_new ({COLUMNS}) SELECT {COLUMNS} FROM notify_messages"),
        )
        .await?;
        exec(&txn, "DROP TABLE notify_messages").await?;
        exec(&txn, "ALTER TABLE notify_messages_new RENAME TO notify_messages").await?;
        for index in [
            "CREATE INDEX idx_notify_messages_tenant_created ON notify_messages (organization_id, unit_id, created_at)",
            "CREATE INDEX idx_notify_messages_status ON notify_messages (status)",
            "CREATE UNIQUE INDEX idx_notify_messages_idempotency ON notify_messages (organization_id, channel, idempotency_key)",
            "CREATE INDEX idx_notify_messages_user ON notify_messages (user_id)",
        ] {
            exec(&txn, index).await?;
        }
        sqlite_foreign_key_check(&txn).await
    }
    .await;
    let result = match result {
        Ok(()) => txn.commit().await,
        Err(e) => {
            txn.rollback().await?;
            Err(e)
        }
    };
    exec(db, "PRAGMA foreign_keys = ON").await?;
    result
}
