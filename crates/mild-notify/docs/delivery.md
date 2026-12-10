# Delivery

Outbox workers deliver what [`send()`](crate::send()) queued. Each worker
round claims due messages, renders them, hands each to the providers of its
channel in priority order, and records every call. A message that could not
be delivered waits and is tried again.

In the examples, `db` is a connection to a database with the tables and `cipher`
a [`BodyCipher`](crate::BodyCipher); their setup (shown in
[Getting started](crate::guide::getting_started)) is left out.

## Workers

A [`Worker`](crate::Worker) needs the database, the checked templates, the
encryption key (to open the bodies) and a [`ProviderPool`](crate::ProviderPool):

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
use std::sync::Arc;
use std::time::Duration;

use mild_notify::{BodyCipher, FileProvider, ProviderPool, Templates, Worker, WorkerConfig};

let pool = ProviderPool::single(Arc::new(FileProvider::new("outbox")));
let worker = Worker::new(
    db.clone(),
    Arc::new(Templates::load()?),
    Arc::new(BodyCipher::new(&[7; 32], &[])), // BodyCipher::from_env in production
    Arc::new(pool),
)
.with_config(WorkerConfig {
    batch_size: 10,                          // messages claimed per round
    lease: Duration::from_secs(60),          // how long a claim is exclusive
    poll_interval: Duration::from_secs(1),   // sleep when nothing is due
    max_attempts: Some(12),                  // then give up; None = retry hourly forever
});

// Run until the shutdown future completes. Here: a task stopped by a channel.
let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
let task = tokio::spawn(async move {
    worker.run(async move { let _ = stopped.await; }).await;
});
// ... your program runs ...
stop.send(()).ok();
task.await?;
# Ok(()) }
```

In a real program, complete the shutdown future on Ctrl-C or SIGTERM; the
worker finishes the round it is in and returns. For tests and tools,
[`Worker::run_once`](crate::Worker::run_once) runs a single round and
returns what happened ([`RunStats`](crate::RunStats)).

Run as many workers as you like, in one process or many, on PostgreSQL: a
claimed message is leased to one worker (`FOR UPDATE SKIP LOCKED`) and
another worker only takes it over after the lease expires. Keep the lease
longer than a message can take: the provider timeout times the number of
providers of a channel (the worker warns at startup if it is not). With
SQLite, run one process.

Delivery is *at least once*: if a worker dies after the provider accepted a
message but before recording it, the message is delivered again after the
lease. Providers get the message id to make that harmless (Resend receives
it as its idempotency key; the file provider overwrites the same file).

## What happens to each message

| result | the message | the outbox row |
|---|---|---|
| a provider accepted it | `sent` | removed |
| every provider had a problem (transient errors, open circuits) | stays `pending` | retried after a backoff |
| the message itself is undeliverable (permanent error) | `failed` | removed |
| out of attempts (`max_attempts`) | `failed` | removed |
| the address was suppressed or the user opted out meanwhile | `suppressed` / `opted_out` | removed |
| the user's quiet hours | stays `pending` | waits until they end; not an attempt |

The backoff after a failed attempt ([`backoff`](crate::backoff)):

| failed attempts | next try after |
|---|---|
| 1 | 1 second |
| 2 | 5 seconds |
| 3 | 30 seconds |
| 4 | 5 minutes |
| 5 or more | 1 hour |

```rust
use std::time::Duration;
use mild_notify::backoff;

assert_eq!(backoff(1), Duration::from_secs(1));
assert_eq!(backoff(4), Duration::from_secs(300));
assert_eq!(backoff(9), Duration::from_secs(3600));
```

Each call is a row in the delivery log, with its attempt number, provider,
the provider's answer and error; see [Tracking](crate::guide::tracking).

## Providers

| provider | name | channels | configured by |
|---|---|---|---|
| [`FileProvider`](crate::FileProvider) | `file` | email, whatsapp | the folder (`file.outbox_dir`, default `outbox`) |
| [`ResendProvider`](crate::ResendProvider) | `resend` | email | `RESEND_API_KEY` and `resend.from` |
| [`SmtpProvider`](crate::SmtpProvider) | `smtp` | email | `smtp.host`, `smtp.from`, optional `SMTP_USERNAME`/`SMTP_PASSWORD` |
| [`WhatsAppProvider`](crate::WhatsAppProvider) | `whatsapp` | whatsapp | `WHATSAPP_ACCESS_TOKEN` and `whatsapp.phone_number_id` |
| [`InboxProvider`](crate::inbox::InboxProvider) | `inbox` | inbox | nothing: it writes to `notify_inbox` |

Names in `UPPER_CASE` are secrets, read from the process environment only.
Names like `resend.from` are *settings*: in the service they are stored in
the database (`mild-notify settings set resend.from "Acme <noreply@acme.example>"`)
and shared by every instance. In your own code every provider reads
everything from an [`Env`](crate::Env), where a setting's environment name
is its upper-case form (`resend.from` is `RESEND_FROM`, `file.outbox_dir` is
`MILD_FILE_OUTBOX_DIR`); [Service](crate::guide::service) lists them all.

### File

Writes each email as `<message id>.eml` (open it with any mail client) and
each WhatsApp message as `<message id>.whatsapp.json` (the Cloud API request
it would send). It is the default for both channels, so nothing leaves the
machine until you configure a real provider.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = std::sync::Arc::new(mild_notify::BodyCipher::new(&[7; 32], &[]));
use std::sync::Arc;

use mild_notify::{Channel, FileProvider, Notification, ProviderPool, Templates, Worker, send};
use serde_json::json;
use uuid::Uuid;

let id = send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(),
    Channel::WhatsApp, "welcome", "+62 812-3456-7890", "welcome-ada-wa")
    .variables(json!({ "name": "Ada" }))).await?.message_id();

let dir = std::env::temp_dir().join("mild-notify-docs-file");
let pool = ProviderPool::single(Arc::new(FileProvider::new(&dir)));
Worker::new(db.clone(), Arc::new(Templates::load()?), cipher, Arc::new(pool))
    .run_once().await?;

let request = std::fs::read_to_string(dir.join(format!("{id}.whatsapp.json")))?;
assert!(request.contains(r#""name": "welcome""#));   // the Meta template name
assert!(request.contains(r#""to": "6281234567890""#));
# Ok(()) }
```

### Resend

Email through [Resend](https://resend.com)'s API. You need an API key
(`RESEND_API_KEY`) and a sender on a domain you verified with Resend
(`resend.from`, e.g. `Acme <noreply@acme.example>`; `onboarding@resend.dev`
works for trying it out). Every request carries the message id as
`Idempotency-Key`. Errors about the message itself (HTTP 422 validation
errors, 451) are permanent; everything else (rate limits, the daily quota,
server errors, an unverified domain, a bad key, network problems) is
transient: retried, and the next provider is tried. Set up Resend's webhooks too, so bounces and complaints reach the
suppression list ([Tracking](crate::guide::tracking)).

### SMTP

Email through any SMTP server: `smtp.host`, `smtp.from`, `smtp.tls`
(`starttls` by default, `tls`, or `none` for a local test server),
`smtp.port` (default by `smtp.tls`: 587, 465, 25), and `SMTP_USERNAME` with
`SMTP_PASSWORD` if the server needs a login. Replies 550-559 (no such
mailbox, address rejected) are permanent; every other failure is transient.

### WhatsApp

Template messages through Meta's WhatsApp Cloud API. You need a system user
access token (`WHATSAPP_ACCESS_TOKEN`) and the sending number's *phone
number id* (`whatsapp.phone_number_id`), both from the app's *WhatsApp → API
Setup* page. Each message is sent as the template named like its type, in
its language (`en` or `id`), with the variables as named parameters, so
those templates must exist and be approved in your WhatsApp Business
account (see [Sending](crate::guide::sending)). Errors about the message itself
(invalid number, unknown template, wrong parameters) are permanent; token,
rate-limit and service errors are transient.

### Inbox

Inbox messages are delivered by storing them for the user. The service adds
this provider itself; in your own worker, add it to the pool:

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
use std::sync::Arc;

use mild_notify::inbox::{InboxHub, InboxProvider};
use mild_notify::{Channel, ProviderPool};

// InboxHub::for_database shares live events between instances on PostgreSQL.
let hub = InboxHub::for_database(&db);
let pool = ProviderPool::new(Default::default())
    .add(Channel::Inbox, 1, Arc::new(InboxProvider::new(db.clone(), hub.clone())))?;
assert_eq!(pool.providers(Channel::Inbox), ["inbox"]);
# Ok(()) }
```

## Choosing providers: the pool

A [`ProviderPool`](crate::ProviderPool) lists the providers of each channel
in priority order. For each message it tries them in turn:

- a provider whose circuit is open is skipped;
- a **transient** error (network, timeout, rate limit, provider down) moves
  on to the next provider right away;
- a **permanent** error (the message cannot be delivered by anyone) stops
  there: the message fails;
- if no provider took it, the message is retried after the backoff.

**In the service**, the lists are settings:

```sh
mild-notify settings set providers.email resend,smtp,file
mild-notify settings set providers.whatsapp whatsapp
```

**In code**, build the pool from an [`Env`](crate::Env) (the same names in
upper case: `MILD_EMAIL_PROVIDERS`, `MILD_WHATSAPP_PROVIDERS`), or add
providers yourself:

```rust
use std::sync::Arc;
use std::time::Duration;

use mild_notify::{BreakerConfig, Channel, Env, FileProvider, PoolConfig, ProviderPool};

let env = Env::from_pairs([
    ("MILD_EMAIL_PROVIDERS", "file"),
    ("MILD_WHATSAPP_PROVIDERS", "file"),
    ("MILD_FILE_OUTBOX_DIR", "outbox"),
]);
let from_env = ProviderPool::from_env(&env)?;
assert_eq!(from_env.providers(Channel::Email), ["file"]);

let by_hand = ProviderPool::new(PoolConfig {
    breaker: BreakerConfig { failure_threshold: 5, cooling_period: Duration::from_secs(30) },
    call_timeout: Duration::from_secs(20),
})
.add(Channel::Email, 1, Arc::new(FileProvider::new("outbox")))?;
assert_eq!(by_hand.providers(Channel::WhatsApp), Vec::<&str>::new());
# Ok::<(), Box<dyn std::error::Error>>(())
```

### Circuit breakers

Every provider has a circuit breaker, shared by the workers that use the
pool. After `breaker.failure_threshold` transient failures in a row
(default 5) the circuit opens: the provider is skipped for
`breaker.cooling_period` (default 30 seconds), then one trial call decides
whether it closes again. A permanent error counts as an answer, not a
failure. A call that takes longer than `providers.timeout_secs` (default 20)
is a transient failure. Breakers live in memory: each instance learns on its
own that a provider is down.

## Your own provider

Implement [`Provider`](crate::Provider) (with the `async-trait` crate,
`cargo add async-trait`) to deliver through anything: another email API, an
SMS gateway standing in for WhatsApp, a queue. Return
[`ProviderError::transient`](crate::ProviderError::transient) when it may
work later or elsewhere, and
[`ProviderError::permanent`](crate::ProviderError::permanent) when the
message itself cannot be delivered. Keep the provider's answer with
[`Delivered::response`](crate::Delivered) or
[`ProviderError::with_response`](crate::ProviderError::with_response): it
goes into the delivery log.

Here a provider that is down, in front of the file provider: the message
fails over and the log shows both calls.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = std::sync::Arc::new(mild_notify::BodyCipher::new(&[7; 32], &[]));
use std::sync::Arc;

use async_trait::async_trait;
use mild_notify::{
    Channel, Delivered, FileProvider, Notification, OutgoingMessage, PoolConfig, Provider,
    ProviderError, ProviderPool, Templates, Worker, send,
};
use serde_json::json;
use uuid::Uuid;

struct Postmark; // stands in for an HTTP API that is down right now

#[async_trait]
impl Provider for Postmark {
    fn name(&self) -> &str {
        "postmark" // stored in the delivery log
    }

    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::Email
    }

    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        // message.recipient, message.rendered.subject / .body, message.id
        // (use it as an idempotency key), message.variables, ...
        let _ = (&message.recipient, &message.rendered.body);
        Err(ProviderError::transient("postmark: connection refused"))
        // On success:
        // Ok(Delivered { provider_message_id: Some(id), response: Some(answer) })
    }
}

let pool = ProviderPool::new(PoolConfig::default())
    .add(Channel::Email, 1, Arc::new(Postmark))?
    .add(Channel::Email, 2, Arc::new(FileProvider::new(std::env::temp_dir().join("mild-notify-docs"))))?;

let id = send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::Email,
    "welcome", "ada@example.com", "welcome-ada").variables(json!({ "name": "Ada" })))
    .await?.message_id();
let worker = Worker::new(db.clone(), Arc::new(Templates::load()?), cipher, Arc::new(pool));
assert_eq!(worker.run_once().await?.sent, 1);

let story: Vec<String> = mild_notify::trace::trace(&db, id).await?.unwrap()
    .timeline.into_iter().map(|e| e.event).collect();
assert_eq!(story[1], "attempt 1: postmark failed: transient: postmark: connection refused");
assert!(story[2].starts_with("attempt 1: file accepted it"));
# Ok(()) }
```

`deliver` is called outside any database transaction. After a crash or an
expired lease the same message can come again, so make a repeated call for
the same `message.id` harmless where the provider allows it.
