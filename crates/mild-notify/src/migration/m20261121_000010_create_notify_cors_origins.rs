//! Decision: the browser origins allowed to call the inbox API (CORS) live in
//! the database, not in each instance's environment. Every instance reads
//! the same list, and adding a client's web app does not need a redeploy:
//! `mild-notify cors add https://app.client.example`.
//!
//! `organization_id` records which organization an origin was added for;
//! the token still decides what a caller can see.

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
                    .table(a("notify_cors_origins"))
                    .col(pk_uuid(a("id")))
                    // scheme://host[:port], as browsers send it in `Origin`.
                    .col(string_len(a("origin"), 255).unique_key())
                    .col(uuid_null(a("organization_id")))
                    .col(text_null(a("note")))
                    .col(timestamp_with_time_zone(a("created_at")))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("notify_cors_origins"))
                    .to_owned(),
            )
            .await
    }
}
