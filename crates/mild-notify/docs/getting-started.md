# Getting started

From nothing to a delivered message you can trace, in five steps. You need
Rust 1.91 or newer and a database: PostgreSQL for production, or SQLite for
development and single-instance installs.

## 1. Add the crate

```sh
cargo add mild-notify
cargo add tokio --features macros,rt-multi-thread
cargo add sea-orm@1.1 serde_json
cargo add uuid --features v7
```

mild-notify uses [SeaORM](https://www.sea-ql.org/SeaORM/) 1.1 for the
database: your application passes its SeaORM connection or transaction to
[`send()`](crate::send()). `serde_json` builds the template variables and
`uuid` the organization, unit and user ids (`v7` for `Uuid::now_v7()`, as in
these examples; any UUIDs work).

To run the service and the operator commands, install the binary too:

```sh
cargo install mild-notify
```

## 2. Create an encryption key

Message bodies (the template variables, which often hold personal data) are
stored encrypted. Create a key once and keep it with your other secrets:

```sh
openssl rand -base64 32
```

Give it to every process that sends or delivers as `MILD_ENCRYPTION_KEY`.
Lose it and stored bodies cannot be opened any more; see
[Data](crate::guide::data) for changing it.

```rust,standalone_crate
use mild_notify::{BodyCipher, Env};

# // SAFETY for the example: a made-up key, set for this process only.
# unsafe { std::env::set_var("MILD_ENCRYPTION_KEY", "bWFkZS11cC1rZXktZm9yLWRvY3Mtb25seS0zMmJ5dGU=") };
let cipher = BodyCipher::from_env(&Env::process())?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

## 3. Create the tables

Every table is prefixed `notify_`, so they can live in your application's
database. Run the migrations at startup:

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
let db = mild_notify::db::connect("sqlite::memory:").await?; // or postgres://...
mild_notify::server::migrate(&db).await?;
# Ok(()) }
```

or from a shell, with `DATABASE_URL` set (the service also migrates when it
starts, unless `MILD_MIGRATE=false`):

```sh
mild-notify migrate
```

[`db::connect`](crate::db::connect) turns on what SQLite needs (WAL, a busy
timeout, foreign keys). With your own SeaORM connection,
[`server::migrate`](crate::server::migrate) works too.

## 4. Send a notification

Call [`send()`](crate::send()) with the transaction that makes the change
the message is about. Nothing is delivered yet: the message and its outbox
row become visible to the workers only when your transaction commits.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Notification, SendOutcome, send};
use sea_orm::TransactionTrait;
use serde_json::json;
use uuid::Uuid;

let organization = Uuid::now_v7(); // your tenant
let unit = Uuid::now_v7();         // a part of it (a shop, a branch, a team)
let ada = Uuid::now_v7();          // the user

let tx = db.begin().await?;
// ... your own changes through `tx` ...
let outcome = send(
    &tx,
    &cipher,
    Notification::new(organization, unit, Channel::Email, "welcome", "ada@example.com", "welcome-ada")
        .user(ada)
        .locale("en")
        .variables(json!({ "name": "Ada" })),
)
.await?;
tx.commit().await?;

assert!(matches!(outcome, SendOutcome::Enqueued(_)));
# Ok(()) }
```

The last argument of [`Notification::new`](crate::Notification::new) is an
idempotency key: sending the same key again (say, after a retried request)
returns the first message instead of a second one. See
[Sending](crate::guide::sending).

## 5. Deliver

Deliveries run in outbox workers. Run them in one of two places.

**In the mild-notify service**, pointed at the same database. It also serves
the inbox API and the provider webhooks:

```sh
export DATABASE_URL=postgres://user:password@localhost/app
export MILD_ENCRYPTION_KEY=...     # the key from step 2
mild-notify                        # same as: mild-notify serve
```

By default email and WhatsApp messages go to the *file* provider, which
writes them to `./outbox/` instead of sending them. Switch to real providers
with one command (every running instance picks it up):

```sh
mild-notify settings set providers.email resend,smtp
```

with their secrets in the service's environment; see [Delivery](crate::guide::delivery).

**Or in your own process**, with a [`Worker`](crate::Worker):

```rust,standalone_crate
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
use std::sync::Arc;

use mild_notify::{BodyCipher, Env, ProviderPool, Templates, Worker};

# unsafe { std::env::set_var("MILD_ENCRYPTION_KEY", "bWFkZS11cC1rZXktZm9yLWRvY3Mtb25seS0zMmJ5dGU=") };
# let outbox = std::env::temp_dir().join("mild-notify-docs-getting-started");
# unsafe { std::env::set_var("MILD_FILE_OUTBOX_DIR", &outbox) };
let env = Env::process();
let worker = Worker::new(
    db.clone(),
    Arc::new(Templates::load()?),        // checks every template once
    Arc::new(BodyCipher::from_env(&env)?),
    Arc::new(ProviderPool::from_env(&env)?), // MILD_EMAIL_PROVIDERS etc., default: files
);

// Until the shutdown future completes (here: at once, for the example).
worker.run(async {}).await;
# Ok(()) }
```

In a real program, spawn `worker.run(shutdown)` on a task and complete the
future when the program stops (see [Delivery](crate::guide::delivery)).

## 6. See what happened

Every message has a trace: when it was sent to mild-notify, each delivery
attempt with the provider's answer, waits, replays, and the final status.
Addresses are masked.

```sh
mild-notify messages list --recipient ada@example.com
mild-notify messages trace <message id>
```

```text
$ mild-notify messages list --recipient ada@example.com
01a20407-4e57-70fd-af29-ed22f147e4cb	2026-11-22T16:11:57.399677+00:00	email	a***@e***.com	welcome	sent	attempts 1

$ mild-notify messages trace 01a20407-4e57-70fd-af29-ed22f147e4cb
message  01a20407-4e57-70fd-af29-ed22f147e4cb
type     welcome by email to a***@e***.com
org/unit 01a20407-4e56-73a1-b12e-e17d598f555e / 01a20407-4e56-73a1-b12e-e17ebace14bd
status   sent (message: sent)
body     kept, encrypted (not shown)

2026-11-22T16:11:57.399677+00:00  sent to mild-notify: welcome by email to a***@e***.com
2026-11-22T16:11:58.391152+00:00  attempt 1: file accepted it (id 01a20407-4e57-70fd-af29-ed22f147e4cb.eml)
2026-11-22T16:11:58.391152+00:00  final status: sent

attempt 1  file  sent
    response: wrote outbox/01a20407-4e57-70fd-af29-ed22f147e4cb.eml
```

From code, [`trace::trace`](crate::trace::trace) returns the same story;
see [Tracking](crate::guide::tracking).

## Next

- Try everything in a browser: the repository's `starter/` runs the service
  with pages to send, read the inbox, trace, replay and set preferences
  (`cargo run -p starter`).
- Read [Sending](crate::guide::sending) for the notification types you can send.
