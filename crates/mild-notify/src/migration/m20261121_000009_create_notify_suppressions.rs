//! Decision: a suppression list. An address on it is never sent to on that
//! channel until it is removed: `send()` and the worker skip it and record
//! the delivery as `suppressed`, with the reason.
//!
//! Addresses are stored normalized (email: lowercase bare address; WhatsApp:
//! digits; inbox: the user id), one row per channel and address. `reason` is
//! a short code (`hard_bounce`, `complaint`, `manual`), `source` says who
//! added it (`resend`, `cli`, ...), and `detail` keeps the provider's
//! explanation.
//!
//! The list is global, not per organization: a hard-bouncing address or a
//! spam complaint hurts the reputation of the shared sending domain whoever
//! sent the message.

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
                    .table(a("notify_suppressions"))
                    .col(pk_uuid(a("id")))
                    .col(string_len(a("channel"), 32))
                    // 320: the longest valid email address.
                    .col(string_len(a("address"), 320))
                    .col(string_len(a("reason"), 64))
                    .col(string_len(a("source"), 64))
                    .col(text_null(a("detail")))
                    .col(timestamp_with_time_zone(a("suppressed_at")))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_notify_suppressions_channel_address")
                    .table(a("notify_suppressions"))
                    .col(a("channel"))
                    .col(a("address"))
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("notify_suppressions"))
                    .to_owned(),
            )
            .await
    }
}
