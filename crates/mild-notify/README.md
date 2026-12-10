# mild-notify

Notifications for applications: email (Resend, SMTP), WhatsApp (Cloud API)
and an in-app inbox, sent through a transactional outbox.

Your application calls [`send()`] inside its own database transaction, next
to the change the message is about. If the transaction rolls back, nothing
is sent; if it commits, an outbox worker delivers the message, retries it
when a provider is down, fails over to the next provider, and records every
attempt. Users choose what they receive and set quiet hours; bounces and
complaints stop further sends; every message can be traced from send to
delivered, and replayed.

mild-notify is both a library (`send()`, the workers, the providers, the
inbox API) and a ready-to-run service binary (`mild-notify`) with a CLI for
operators. Both use one database: PostgreSQL, or SQLite for a single
instance.

## Features

| feature | what it gives you | guide |
|---|---|---|
| Transactional outbox | `send()` in your transaction; nothing is sent if it rolls back; idempotency keys | [Sending] |
| Templates | typed notification types, templates in English and Indonesian, checked at startup | [Sending] |
| Channels and providers | email through Resend, SMTP or files; WhatsApp through the Cloud API or files; an in-app inbox; your own provider | [Delivery] |
| Retries and failover | backoff (1 s, 5 s, 30 s, 5 min, then hourly), providers in priority order, a circuit breaker per provider | [Delivery] |
| Delivery tracking | Resend and WhatsApp webhooks move deliveries to delivered, read or failed | [Tracking] |
| Suppression list | hard bounces and spam complaints stop further sends to that address | [Tracking] |
| Delivery log and replay | trace a message through every attempt; find messages by recipient, status, dates; send a failed one again | [Tracking] |
| Preferences and quiet hours | users turn types or channels off and set quiet hours in their time zone | [Users] |
| In-app inbox | HTTP API (list, unread count, mark read) and live updates over server-sent events | [Users] |
| Data protection | message bodies encrypted at rest (AES-256-GCM), deleted after a retention period; addresses masked in the log | [Data] |
| Service and CLI | one binary: workers, inbox API, webhooks; shared settings in the database; several instances | [Service] |

## How it fits together

```text
your application                         mild-notify (service or library)
----------------                         ---------------------------------
BEGIN
  UPDATE orders ...
  send(&tx, &cipher, notification)  -->  notify_messages + notify_outbox
COMMIT                                          |
                                                v
                                    outbox worker: render, pick provider,
                                    deliver, retry, record the attempt
                                                |
                      +-------------------------+------------------------+
                      v                         v                        v
              email (Resend/SMTP)      WhatsApp (Cloud API)      in-app inbox
                      |                         |                 (HTTP + SSE)
                      +---- webhooks: delivered, read, bounced ---+
```

Your application needs the library to call `send()`. The deliveries can
then run in the `mild-notify` service (`cargo install mild-notify`) pointed
at the same database, or in your own process (see [Getting started]).

## Quick start

Add the crate and the crates its API uses:

```sh
cargo add mild-notify
cargo add tokio --features macros,rt-multi-thread
cargo add sea-orm@1.1 serde_json
cargo add uuid --features v7
```

Send a welcome email and deliver it. The file provider writes the email to a
folder instead of sending it, so this runs without any account:

```rust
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
    // ... your own changes, through the same `tx` ...
    let outcome = send(
        &tx,
        &cipher,
        Notification::new(organization, unit, Channel::Email, "welcome", "ada@example.com", "welcome-ada")
            .variables(json!({ "name": "Ada" })),
    )
    .await?;
    tx.commit().await?;

    // A worker delivers it. Here through the file provider: one .eml file per email.
    let outbox = std::env::temp_dir().join("mild-notify-readme");
    let pool = ProviderPool::single(Arc::new(FileProvider::new(&outbox)));
    let worker = Worker::new(db.clone(), Arc::new(Templates::load()?), cipher, Arc::new(pool));
    let stats = worker.run_once().await?;
    assert_eq!(stats.sent, 1);

    // The delivery log: every step, with the address masked.
    let trace = mild_notify::trace::trace(&db, outcome.message_id()).await?.unwrap();
    for event in &trace.timeline {
        println!("{}", event.event);
    }
    assert_eq!(trace.message.recipient, "a***@e***.com");
    assert!(outbox.join(format!("{}.eml", outcome.message_id())).exists());
    Ok(())
}
```

It prints:

```text
sent to mild-notify: welcome by email to a***@e***.com
attempt 1: file accepted it (id <message id>.eml)
final status: sent
```

The same program is `examples/quickstart.rs` in the repository.

### Or run the service

```sh
cargo install mild-notify
export DATABASE_URL=postgres://user:password@localhost/app
export MILD_ENCRYPTION_KEY="$(openssl rand -base64 32)"   # keep it: it opens the stored bodies
mild-notify migrate
mild-notify                      # workers, inbox API and webhooks on 0.0.0.0:8080
```

Your application calls `send()` against the same database; the service
delivers. See [Service] for every setting and command.

## Documentation

The guide is part of the API documentation:

1. [Getting started]: install, create the tables, send, deliver, look at the log
2. [Sending]: notifications, channels, types and templates, idempotency, outcomes
3. [Delivery]: workers, retries, providers, failover, your own provider
4. [Tracking]: webhooks, statuses, suppression list, delivery log, replay
5. [Users]: preferences, quiet hours, the in-app inbox API
6. [Data]: encryption, key rotation, retention, masking
7. [Service]: the binary: configuration, settings, HTTP routes, CLI, several instances, deployment
8. [Structure]: modules, tables, the life of a message
9. [Examples]: runnable programs

## Requirements and limits

- Rust 1.91 or newer, tokio.
- PostgreSQL (any number of instances) or SQLite (one instance). Every table
  is prefixed `notify_`, so it can share your application's database.
- The notification types are a fixed catalog compiled into the crate:
  `welcome`, `password_reset` and `order_shipped`, in English (`en`) and
  Indonesian (`id`). See [Sending] for what that means.

## License

Licensed under either of the Apache License, Version 2.0 (`LICENSE-APACHE`)
or the MIT license (`LICENSE-MIT`), at your option.

[`send()`]: https://docs.rs/mild-notify/latest/mild_notify/send/fn.send.html
[Getting started]: https://docs.rs/mild-notify/latest/mild_notify/guide/getting_started/index.html
[Sending]: https://docs.rs/mild-notify/latest/mild_notify/guide/sending/index.html
[Delivery]: https://docs.rs/mild-notify/latest/mild_notify/guide/delivery/index.html
[Tracking]: https://docs.rs/mild-notify/latest/mild_notify/guide/tracking/index.html
[Users]: https://docs.rs/mild-notify/latest/mild_notify/guide/users/index.html
[Data]: https://docs.rs/mild-notify/latest/mild_notify/guide/data/index.html
[Service]: https://docs.rs/mild-notify/latest/mild_notify/guide/service/index.html
[Structure]: https://docs.rs/mild-notify/latest/mild_notify/guide/structure/index.html
[Examples]: https://docs.rs/mild-notify/latest/mild_notify/guide/examples/index.html
