//! Decision: quiet hours per user, in the user's own time zone. Between
//! `starts_at` and `ends_at` local time (which may cross midnight, e.g.
//! 22:00-07:00), non-urgent email and WhatsApp messages wait until the quiet
//! hours end. Urgent notification types (e.g. password resets) and the
//! in-app inbox, which makes no noise, are not held back.
//!
//! `time_zone` is an IANA name (`Asia/Jakarta`), so daylight saving time is
//! handled where it applies.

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
                    .table(a("notify_quiet_hours"))
                    .col(uuid(a("user_id")).primary_key())
                    .col(string_len(a("time_zone"), 64))
                    .col(time(a("starts_at")))
                    .col(time(a("ends_at")))
                    .col(timestamp_with_time_zone(a("updated_at")))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("notify_quiet_hours"))
                    .to_owned(),
            )
            .await
    }
}
