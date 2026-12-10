//! Schema migrations. Every table, including the migration bookkeeping
//! table, is named with the `notify_` prefix.
//!
//! Migrations are history: once a migration has been committed, it is never
//! edited. A change of mind goes into a new migration, which records the
//! decision and converts existing data.
//!
//! 1. 000001-000003: the first tables, with bigint ids and text tenant ids.
//! 2. 000004: every id becomes a UUID (existing rows are converted).
//! 3. 000005: messages get an idempotency key, unique per organization and channel.
//! 4. 000006: outbox rows get a lease token, so a worker whose lease was taken
//!    over cannot finish the row.
//! 5. 000007: deliveries record provider status reports (`delivered_at`,
//!    `read_at`; statuses `delivered`, `read`).
//! 6. 000008: `notify_inbox`, the in-app inbox (user, message, read at).
//! 7. 000009: `notify_suppressions`, addresses never sent to (bounces,
//!    complaints, manual), until removed.
//! 8. 000010: `notify_cors_origins`, browser origins allowed to call the inbox
//!    API, shared by every instance.
//! 9. 000011: `notify_settings`, settings shared by every instance (no
//!    redeploy to change them); the environment keeps secrets and
//!    per-instance values.
//! 10. 000012: messages name the user they are for (`user_id`).
//! 11. 000013: `notify_preferences`, what each user wants per channel and type.
//! 12. 000014: `notify_quiet_hours`, per user, in their time zone.
//! 13. 000015: message bodies encrypted (AES-256-GCM), deletable by retention.
//! 14. 000016: delivery log rows name their attempt and keep the provider's response.
//! 15. 000017: messages findable by recipient after retention (`recipient_hash`).
//! 16. 000018: `notify_message_events`, quiet-hour waits and replays, for the trace.

use sea_orm_migration::prelude::*;

mod m20261121_000001_create_notify_messages;
mod m20261121_000002_create_notify_outbox;
mod m20261121_000003_create_notify_deliveries;
mod m20261121_000004_convert_ids_to_uuid;
mod m20261121_000005_add_message_idempotency_key;
mod m20261121_000006_add_outbox_lease_token;
mod m20261121_000007_add_delivery_status_times;
mod m20261121_000008_create_notify_inbox;
mod m20261121_000009_create_notify_suppressions;
mod m20261121_000010_create_notify_cors_origins;
mod m20261121_000011_create_notify_settings;
mod m20261121_000012_add_message_user_id;
mod m20261121_000013_create_notify_preferences;
mod m20261121_000014_create_notify_quiet_hours;
mod m20261121_000015_encrypt_message_bodies;
mod m20261121_000016_add_delivery_attempt_and_response;
mod m20261121_000017_add_message_recipient_hash;
mod m20261121_000018_create_notify_message_events;
mod support;

pub(crate) use m20261121_000001_create_notify_messages::NotifyMessages;

/// Prefix shared by every table this crate creates.
pub const TABLE_PREFIX: &str = "notify_";

/// Name of the table that records applied migrations.
pub const MIGRATION_TABLE: &str = "notify_migrations";

/// The migrations, in order. `mild_notify::server::migrate` runs them (with a lock on PostgreSQL); `Migrator::up` from `sea_orm_migration::MigratorTrait` works too.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261121_000001_create_notify_messages::Migration),
            Box::new(m20261121_000002_create_notify_outbox::Migration),
            Box::new(m20261121_000003_create_notify_deliveries::Migration),
            Box::new(m20261121_000004_convert_ids_to_uuid::Migration),
            Box::new(m20261121_000005_add_message_idempotency_key::Migration),
            Box::new(m20261121_000006_add_outbox_lease_token::Migration),
            Box::new(m20261121_000007_add_delivery_status_times::Migration),
            Box::new(m20261121_000008_create_notify_inbox::Migration),
            Box::new(m20261121_000009_create_notify_suppressions::Migration),
            Box::new(m20261121_000010_create_notify_cors_origins::Migration),
            Box::new(m20261121_000011_create_notify_settings::Migration),
            Box::new(m20261121_000012_add_message_user_id::Migration),
            Box::new(m20261121_000013_create_notify_preferences::Migration),
            Box::new(m20261121_000014_create_notify_quiet_hours::Migration),
            Box::new(m20261121_000015_encrypt_message_bodies::Migration),
            Box::new(m20261121_000016_add_delivery_attempt_and_response::Migration),
            Box::new(m20261121_000017_add_message_recipient_hash::Migration),
            Box::new(m20261121_000018_create_notify_message_events::Migration),
        ]
    }

    fn migration_table_name() -> DynIden {
        Alias::new(MIGRATION_TABLE).into_iden()
    }
}

/// 64-bit auto-increment primary key (`bigserial` on PostgreSQL,
/// `integer primary key autoincrement` on SQLite).
pub(crate) fn big_pk_auto<T: IntoIden>(name: T) -> ColumnDef {
    sea_orm_migration::schema::big_integer(name)
        .auto_increment()
        .primary_key()
        .take()
}
