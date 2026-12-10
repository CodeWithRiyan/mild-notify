//! Shared settings live in the database and take effect without a restart.

mod common;

use std::sync::Arc;

use common::test_db;
use mild_notify::migration::Migrator;
use mild_notify::server::{self, ServerConfig};
use mild_notify::{Channel, Env, Templates, settings};
use sea_orm_migration::MigratorTrait;

fn env() -> Env {
    Env::from_pairs([
        ("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY),
        // A shared setting in the environment is ignored now.
        ("MILD_EMAIL_PROVIDERS", "smtp"),
    ])
}

#[tokio::test]
async fn changed_settings_rebuild_the_providers_without_a_restart() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let env = env();
    let service = server::build(
        &env,
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        &ServerConfig::from_env(&env).unwrap(),
    )
    .await
    .unwrap();
    // Nothing stored: the defaults, whatever the environment says.
    assert_eq!(service.pool().providers(Channel::Email), ["file"]);
    assert_eq!(service.config.retention_days(), 30);

    // An operator changes them (`mild-notify settings set ...`).
    common::store_settings(
        &db.conn,
        &[
            ("smtp.host", "smtp.example.test"),
            ("smtp.from", "Mild <noreply@example.test>"),
            ("providers.email", "smtp,file"),
            ("retention.days", "7"),
        ],
    )
    .await;
    // Every instance reloads (NOTIFY on PostgreSQL, at the latest every 30 s).
    service.config.reload_now().await;
    assert_eq!(service.pool().providers(Channel::Email), ["smtp", "file"]);
    assert_eq!(service.config.retention_days(), 7);

    // Settings that cannot work (Resend without its API key in the
    // environment) are refused; the providers in use stay.
    common::store_settings(&db.conn, &[("providers.email", "resend")]).await;
    service.config.reload_now().await;
    assert_eq!(service.pool().providers(Channel::Email), ["smtp", "file"]);

    settings::unset(&db.conn, "providers.email")
        .await
        .unwrap()
        .unwrap();
    service.config.reload_now().await;
    assert_eq!(service.pool().providers(Channel::Email), ["file"]);
    db.cleanup().await;
}

#[tokio::test]
async fn settings_are_checked_before_they_are_stored() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let err = settings::set(&db.conn, "providers.email", "resend,sendgrid")
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "providers.email: unknown provider \"sendgrid\" (known: resend, smtp, file)"
    );
    let err = settings::set(&db.conn, "nope", "1")
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "unknown setting \"nope\" (see `mild-notify settings list`)"
    );
    // Secrets cannot be stored at all.
    assert!(
        settings::set(&db.conn, "RESEND_API_KEY", "re_x")
            .await
            .unwrap()
            .is_err()
    );
    assert!(settings::load(&db.conn).await.unwrap().is_empty());
    db.cleanup().await;
}
