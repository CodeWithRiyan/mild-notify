# Structure

How the code is organized, what is stored where, and what happens to a
message from `send()` to delivered.

## The life of a message

```text
send(tx, cipher, notification)                       [send]
  │ checks: type, channel, variables, key            [templates]
  │ suppression list and preferences                 [gate, suppression, preferences]
  ├─ blocked: message `suppressed` / `opted_out`, a delivery row says why
  └─ message `pending` (body encrypted) + outbox row  [crypto, entity]
        │ visible when the caller's transaction commits
        ▼
Worker round                                          [worker]
  claim due outbox rows with a lease
  check suppression and preferences again
  quiet hours? → wait until they end (an event in the trace)
  decrypt the body, render the template              [crypto, templates]
  ProviderPool: providers in priority order,         [provider]
                circuit breakers, failover
  ├─ accepted   → delivery `sent`, message `sent`, outbox row removed
  ├─ transient  → delivery `failed`, retry after backoff
  └─ permanent  → delivery `failed`, message `failed`
        ▼
Provider webhooks                                     [webhook]
  delivered / read / failed; bounces and complaints → suppression list
        ▼
Delivery log, replay, retention                       [trace, replay, retention]
```

## Modules

| module | what it does |
|---|---|
| [`send`](mod@crate::send) | [`Notification`](crate::Notification) and [`send()`](crate::send()): store and enqueue in the caller's transaction |
| [`templates`](crate::templates) | the notification type catalog and the bundled templates; loading, checking, rendering |
| [`worker`](crate::worker) | the outbox worker: claim, deliver, retry, record |
| [`provider`](crate::provider) | the [`Provider`](crate::Provider) trait, the pool with circuit breakers, and the providers: file, Resend, SMTP, WhatsApp; [`Env`](crate::Env) for configuration |
| [`inbox`](crate::inbox) | the in-app inbox: its provider, HTTP routes, token check, live event hub |
| [`webhook`](crate::webhook) | Resend and WhatsApp webhooks; applying status reports |
| [`gate`](crate::gate) | the checks before sending: suppression list and preferences |
| [`suppression`](crate::suppression) | the suppression list |
| [`preferences`](crate::preferences) | user preferences and quiet hours |
| [`trace`](crate::trace) | the delivery log: finding messages, tracing one |
| [`replay`](mod@crate::replay) | sending a failed message again |
| [`crypto`](crate::crypto) | body encryption and recipient hashes |
| [`retention`](crate::retention) | deleting old bodies |
| [`mask`](crate::mask) | masking addresses for the log |
| [`settings`](crate::settings) | settings shared by every instance, stored in the database |
| [`cors`](crate::cors) | browser origins allowed to call the inbox API |
| [`server`](crate::server) | the service: configuration, routes, workers, background jobs |
| [`db`](crate::db) | connecting to PostgreSQL or SQLite |
| [`migration`](crate::migration) | the schema, as a list of migrations |
| [`entity`](crate::entity) | SeaORM entities for the tables |
| [`guide`](crate::guide) | this guide |

The binary (`src/main.rs`) is the command line around [`server::run`](crate::server::run)
and these modules.

## Tables

Every table is prefixed `notify_`, so they can share a database with your
application.

| table | one row per |
|---|---|
| `notify_messages` | message: type, channel, recipient (masked after retention), status, encrypted body, recipient hash |
| `notify_outbox` | message still to deliver: next attempt time, attempts so far, lease |
| `notify_deliveries` | provider call (or skip): attempt, provider, status, provider id and answer, error, delivered/read times |
| `notify_message_events` | quiet-hour wait or replay of a message |
| `notify_inbox` | inbox item: user, message, read time |
| `notify_suppressions` | suppressed address: channel, reason, source, detail |
| `notify_preferences` | user, channel and type turned on or off |
| `notify_quiet_hours` | user's quiet hours and time zone |
| `notify_settings` | shared setting |
| `notify_cors_origins` | allowed browser origin |
| `notify_migrations` | applied migration |

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
use sea_orm::{ConnectionTrait, Statement};

let db = mild_notify::db::connect("sqlite::memory:").await?;
mild_notify::server::migrate(&db).await?;

let rows = db.query_all(Statement::from_string(db.get_database_backend(),
    "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'notify%' ORDER BY name")).await?;
let tables: Vec<String> = rows.iter().map(|r| r.try_get("", "name")).collect::<Result<_, _>>()?;
assert_eq!(tables, [
    "notify_cors_origins", "notify_deliveries", "notify_inbox", "notify_message_events",
    "notify_messages", "notify_migrations", "notify_outbox", "notify_preferences",
    "notify_quiet_hours", "notify_settings", "notify_suppressions",
]);
# Ok(()) }
```

Migrations are history: each one records a decision (see the list in
[`migration`](crate::migration)), and a change to the schema is always a new
migration, never an edit of one that already ran.

## The package

```text
mild-notify/
├── src/
│   ├── lib.rs            the library; its documentation is README.md
│   ├── main.rs           the mild-notify binary
│   ├── guide.rs          the guide: docs/*.md
│   └── <modules>         see the table above
├── templates/<type>/<channel>.<language>.jinja
├── docs/                 the guide chapters
├── examples/             runnable programs (guide: Examples)
└── README.md
```

The repository also has the tests (`tests/`: SQLite and PostgreSQL, recorded
provider fixtures, live tests against the providers' sandboxes), `starter/`
(a local playground with HTML pages) and `ci.sh`.
