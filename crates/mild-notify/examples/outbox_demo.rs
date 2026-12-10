//! Demo for the send() guarantee, using `connect_from_env()` and `./outbox/`.
//!
//!     cargo run --example outbox_demo      (from the project folder)
//!
//! 1. Enqueues an email in a transaction and rolls it back.
//! 2. Enqueues an email in a transaction and commits it.
//! 3. Runs one worker round with the providers from the environment
//!    (`MILD_EMAIL_PROVIDERS`, default `file`, which writes to ./outbox/).
//!
//! Only the committed message appears in ./outbox/. The idempotency keys are
//! fixed, so running the demo again enqueues nothing new and ./outbox/ still
//! has that message exactly once.

use mild_notify::migration::Migrator;
use std::sync::Arc;

use mild_notify::provider::DEFAULT_OUTBOX_DIR;
use mild_notify::{
    BodyCipher, Channel, Env, Notification, ProviderPool, Templates, Worker, db, send,
};

/// Demo only: real deployments set MILD_ENCRYPTION_KEY (openssl rand -base64 32).
const DEMO_KEY: &str = "ZGVtby1vbmx5LWtleS1ub3QtZm9yLXByb2R1Y3Rpb24=";
use sea_orm::TransactionTrait;
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0d01);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0d02);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_target(false).init();

    // Startup: a broken template stops here, before anything is sent.
    let templates = Arc::new(Templates::load()?);
    let env = Env::process();
    let pool = Arc::new(ProviderPool::from_env(&env)?);
    let cipher = Arc::new(match env.get("MILD_ENCRYPTION_KEY") {
        Some(_) => BodyCipher::from_env(&env)?,
        None => BodyCipher::from_env(&Env::from_pairs([("MILD_ENCRYPTION_KEY", DEMO_KEY)]))?,
    });
    println!("providers:   {pool:?}");
    let db = db::connect_from_env().await?;
    Migrator::up(&db, None).await?;

    let welcome = |recipient: &str, key: &str| {
        Notification::new(ORG, UNIT, Channel::Email, "welcome", recipient, key)
            .locale("id-ID")
            .variables(json!({ "name": recipient.split('@').next().unwrap_or(recipient) }))
    };

    let tx = db.begin().await?;
    let rolled_back = send(
        &tx,
        &cipher,
        welcome("rolled-back@example.com", "demo-rolled-back"),
    )
    .await?;
    tx.rollback().await?;
    println!("rolled back: {rolled_back:?}");

    let tx = db.begin().await?;
    let committed = send(
        &tx,
        &cipher,
        welcome("committed@example.com", "demo-committed"),
    )
    .await?;
    tx.commit().await?;
    println!("committed:   {committed:?}");

    let dir = std::path::PathBuf::from(
        env.get("MILD_FILE_OUTBOX_DIR")
            .unwrap_or_else(|| DEFAULT_OUTBOX_DIR.to_owned()),
    );
    let stats = Worker::new(db.clone(), templates, cipher.clone(), pool)
        .run_once()
        .await?;
    println!("worker:      {stats:?}");

    let mut files: Vec<_> = std::fs::read_dir(&dir)?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    files.sort();
    println!("{}/ contains {} file(s):", dir.display(), files.len());
    for f in &files {
        println!("  {f}");
    }
    let count = |id: Uuid| {
        files
            .iter()
            .filter(|f| f.starts_with(&id.to_string()))
            .count()
    };
    println!(
        "rolled-back message files: {}",
        count(rolled_back.message_id())
    );
    println!(
        "committed message files:   {}",
        count(committed.message_id())
    );
    Ok(())
}
