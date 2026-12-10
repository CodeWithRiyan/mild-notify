//! The README's quick start: send a welcome email in a transaction, deliver
//! it through the file provider, print its trace.
//!
//!     cargo run --example quickstart
//!
//! Uses an in-memory SQLite database and writes the email to
//! `<temp dir>/mild-notify-quickstart/<message id>.eml`. No account needed.

use std::sync::Arc;

use mild_notify::{
    BodyCipher, Channel, FileProvider, Notification, ProviderPool, Templates, Worker, send,
};
use sea_orm::TransactionTrait;
use serde_json::json;
use uuid::Uuid;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A database with the notify_* tables (PostgreSQL in production).
    let db = mild_notify::db::connect("sqlite::memory:").await?;
    mild_notify::server::migrate(&db).await?;

    // Message bodies are stored encrypted. In production:
    // BodyCipher::from_env(&mild_notify::Env::process()) reads MILD_ENCRYPTION_KEY.
    let cipher = Arc::new(BodyCipher::new(&[7; 32], &[]));

    // In your application: enqueue inside your own transaction.
    let (organization, unit) = (Uuid::now_v7(), Uuid::now_v7());
    let tx = db.begin().await?;
    let outcome = send(
        &tx,
        &cipher,
        Notification::new(
            organization,
            unit,
            Channel::Email,
            "welcome",
            "ada@example.com",
            "welcome-ada",
        )
        .variables(json!({ "name": "Ada" })),
    )
    .await?;
    tx.commit().await?;

    // A worker delivers it, here through the file provider.
    let outbox = std::env::temp_dir().join("mild-notify-quickstart");
    let pool = ProviderPool::single(Arc::new(FileProvider::new(&outbox)));
    let worker = Worker::new(
        db.clone(),
        Arc::new(Templates::load()?),
        cipher,
        Arc::new(pool),
    );
    let stats = worker.run_once().await?;
    println!("delivered: {}", stats.sent);

    // The delivery log.
    let trace = mild_notify::trace::trace(&db, outcome.message_id())
        .await?
        .expect("the message exists");
    for event in &trace.timeline {
        println!("{}", event.event);
    }
    let file = outbox.join(format!("{}.eml", outcome.message_id()));
    println!("\nthe email: {}\n", file.display());
    print!("{}", std::fs::read_to_string(file)?);
    Ok(())
}
