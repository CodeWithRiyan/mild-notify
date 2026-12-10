//! Your own provider, failover and the circuit breaker.
//!
//!     cargo run --example custom_provider
//!
//! "postmark" stands in for an email API that is down. The pool tries it
//! first and fails over to the file provider, so every email is still
//! delivered. After 3 failures in a row its circuit opens: later messages
//! skip it without calling it, until the cooling period ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mild_notify::{
    BodyCipher, BreakerConfig, Channel, Delivered, FileProvider, Notification, OutgoingMessage,
    PoolConfig, Provider, ProviderError, ProviderPool, Templates, Worker, send,
};
use serde_json::json;
use uuid::Uuid;

/// An email API that refuses every connection, and counts the calls.
#[derive(Default)]
struct Postmark {
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for Postmark {
    fn name(&self) -> &str {
        "postmark"
    }

    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::Email
    }

    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // A real provider would send message.rendered.subject / .body to
        // message.recipient, with message.id as its idempotency key, and
        // return Ok(Delivered { provider_message_id, response }).
        let _ = message;
        Err(ProviderError::transient("postmark: connection refused"))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = mild_notify::db::connect("sqlite::memory:").await?;
    mild_notify::server::migrate(&db).await?;
    let cipher = Arc::new(BodyCipher::new(&[7; 32], &[]));

    let postmark = Arc::new(Postmark::default());
    let outbox = std::env::temp_dir().join("mild-notify-custom-provider");
    let pool = ProviderPool::new(PoolConfig {
        breaker: BreakerConfig {
            failure_threshold: 3,
            cooling_period: Duration::from_secs(30),
        },
        call_timeout: Duration::from_secs(10),
    })
    .add(Channel::Email, 1, postmark.clone())?
    .add(Channel::Email, 2, Arc::new(FileProvider::new(&outbox)))?;

    let (org, unit) = (Uuid::now_v7(), Uuid::now_v7());
    let mut ids = Vec::new();
    for i in 1..=5 {
        let n = Notification::new(
            org,
            unit,
            Channel::Email,
            "welcome",
            format!("user{i}@example.com"),
            format!("welcome-{i}"),
        )
        .variables(json!({ "name": format!("User {i}") }));
        ids.push(send(&db, &cipher, n).await?.message_id());
    }

    let worker = Worker::new(
        db.clone(),
        Arc::new(Templates::load()?),
        cipher,
        Arc::new(pool),
    );
    let stats = worker.run_once().await?;
    println!(
        "delivered {} of 5; postmark was called {} times",
        stats.sent,
        postmark.calls.load(Ordering::SeqCst)
    );

    for id in [ids[0], ids[4]] {
        let trace = mild_notify::trace::trace(&db, id).await?.expect("exists");
        println!("\n{}:", trace.message.recipient);
        for event in trace.timeline {
            println!("  {}", event.event);
        }
    }
    Ok(())
}
