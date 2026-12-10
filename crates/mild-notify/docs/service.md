# The service

`mild-notify` is one binary. With no arguments (or `serve`) it runs the
outbox workers, the inbox API and the provider webhooks. Its subcommands are
the operator's tools: migrations, suppressions, CORS origins, settings,
retention, and the delivery log.

```sh
cargo install mild-notify
mild-notify --help
```

## Configuration

Configuration lives in two places, on purpose:

- **The environment**: secrets, and what differs between instances. Set it
  with your service manager (the binary does not read `.env` files).
- **The database**: everything every instance shares, changed with
  `mild-notify settings set` and picked up by every running instance within
  30 seconds (at once on PostgreSQL), no restart.

### Environment

| variable | |
|---|---|
| `DATABASE_URL` | `postgres://user:password@host/db` (add `?sslmode=require` for TLS), or `sqlite://path/to.db?mode=rwc`. Unset: SQLite `./mild_notify.db`, with a warning. |
| `MILD_ENCRYPTION_KEY` | required: the key for message bodies, 32 bytes in base64 ([Data](crate::guide::data)) |
| `MILD_ENCRYPTION_OLD_KEYS` | previous keys, comma-separated, still accepted for reading |
| `MILD_HTTP_ADDR` | listen address, default `0.0.0.0:8080` |
| `MILD_WORKERS` | outbox workers in this instance, default 1 |
| `MILD_WORKER_POLL_SECS` | how often an idle worker looks for due messages, default 1 |
| `MILD_MIGRATE` | run pending migrations at startup, default `true` |
| `MILD_INBOX_JWT_SECRET` | enables the inbox and preferences API: the HS256 token secret, at least 32 bytes ([Users](crate::guide::users)) |
| `RESEND_API_KEY` | Resend API key (`re_...`) |
| `RESEND_WEBHOOK_SECRET_DELIVERY`, `RESEND_WEBHOOK_SECRET_BOUNCE`, `RESEND_WEBHOOK_SECRET_COMPLAINT` | signing secrets of the three Resend webhook endpoints ([Tracking](crate::guide::tracking)) |
| `RESEND_WEBHOOK_SECRET` | used for a Resend webhook endpoint without its own secret |
| `SMTP_USERNAME`, `SMTP_PASSWORD` | SMTP login, if the server needs one |
| `WHATSAPP_ACCESS_TOKEN` | WhatsApp Cloud API token |
| `WHATSAPP_APP_SECRET`, `WHATSAPP_WEBHOOK_VERIFY_TOKEN` | enable the WhatsApp status webhook |
| `RUST_LOG` | log filter, e.g. `info` or `mild_notify=debug` |

Generate secrets with `openssl rand -base64 32`.

### Settings

| setting | default | |
|---|---|---|
| `providers.email` | `file` | email providers in priority order: `resend`, `smtp`, `file` |
| `providers.whatsapp` | `file` | WhatsApp providers in priority order: `whatsapp`, `file` |
| `providers.timeout_secs` | `20` | longest a provider call may take |
| `breaker.failure_threshold` | `5` | failures in a row that open a provider's circuit |
| `breaker.cooling_secs` | `30` | how long an open circuit waits before a trial call |
| `file.outbox_dir` | `outbox` | where the file provider writes |
| `resend.from` | | sender, e.g. `Acme <noreply@acme.example>` (a verified domain) |
| `resend.base_url` | `https://api.resend.com` | Resend API base URL |
| `resend.timeout_secs` | `15` | Resend request timeout |
| `smtp.host` | | SMTP server |
| `smtp.port` | | SMTP port (default by `smtp.tls`: 587, 465, 25) |
| `smtp.tls` | `starttls` | SMTP encryption: `starttls`, `tls` or `none` |
| `smtp.from` | | SMTP sender |
| `smtp.timeout_secs` | `15` | SMTP timeout |
| `whatsapp.phone_number_id` | | sending phone number id |
| `whatsapp.api_version` | `v24.0` | Graph API version |
| `whatsapp.graph_url` | `https://graph.facebook.com` | Graph API base URL |
| `whatsapp.timeout_secs` | `15` | WhatsApp request timeout |
| `retention.days` | `30` | days message bodies are kept; delivery records stay |

```sh
mild-notify settings list                       # every setting, its value, what it does
mild-notify settings get providers.email
mild-notify settings set resend.from "Acme <noreply@acme.example>"
mild-notify settings set providers.email resend,smtp
mild-notify settings unset providers.email      # back to the default
```

A value is checked before it is stored (a known provider, a number, an
address, a URL). When the providers change, each instance builds the new
ones before switching; if that fails (say `resend` is listed but
`RESEND_API_KEY` is not set on that instance), it keeps the current
providers and logs why.

In your own code, every setting is read from an [`Env`](crate::Env) under its
environment name: `MILD_EMAIL_PROVIDERS`, `MILD_WHATSAPP_PROVIDERS`,
`MILD_PROVIDER_TIMEOUT_SECS`, `MILD_BREAKER_FAILURE_THRESHOLD`,
`MILD_BREAKER_COOLING_SECS`, `MILD_FILE_OUTBOX_DIR`, `RESEND_FROM`,
`RESEND_BASE_URL`, `RESEND_TIMEOUT_SECS`, `SMTP_HOST`, `SMTP_PORT`,
`SMTP_TLS`, `SMTP_FROM`, `SMTP_TIMEOUT_SECS`, `WHATSAPP_PHONE_NUMBER_ID`,
`WHATSAPP_API_VERSION`, `WHATSAPP_GRAPH_URL`, `WHATSAPP_TIMEOUT_SECS`,
`MILD_RETENTION_DAYS`. The service ignores these names in its environment
(and warns): there, the database is the one place for shared settings.

## Starting and stopping

When it starts, the service:

1. loads and test-renders every template (a broken one stops it here),
2. connects to the database and runs pending migrations (several instances
   starting together take turns),
3. builds the providers from the settings,
4. starts `MILD_WORKERS` workers and serves HTTP on `MILD_HTTP_ADDR`,
5. every hour: encrypts bodies stored before encryption existed and applies
   retention.

On SIGTERM or Ctrl-C it stops accepting requests, closes the live inbox
streams, lets each worker finish its round, and exits.

## HTTP routes

| route | |
|---|---|
| `GET /healthz` | `{"status":"ok"}`, or 503 when the database does not answer |
| `/inbox`, `/inbox/...`, `/preferences`, `/preferences/quiet-hours` | the inbox and preferences API, when `MILD_INBOX_JWT_SECRET` is set ([Users](crate::guide::users)) |
| `GET`/`POST /webhooks/whatsapp` | WhatsApp status webhook, when its secrets are set ([Tracking](crate::guide::tracking)) |
| `POST /webhooks/resend/delivery`, `/bounce`, `/complaint` | Resend webhooks, each when its secret is set |

The service speaks plain HTTP. Put HTTPS in front of it (Caddy, nginx, a
load balancer, a tunnel); outgoing connections (providers, PostgreSQL) use
TLS built into the binary.

## Commands

Every command reads `DATABASE_URL` like the server, so it can run anywhere
that reaches the database. `messages list` and `retention run` also need
`MILD_ENCRYPTION_KEY` (recipient search uses a keyed hash; retention keeps
that hash when it masks an address).

```sh
mild-notify                      # the server; same as: mild-notify serve
mild-notify migrate              # pending migrations, then exit

mild-notify settings list
mild-notify settings get retention.days
mild-notify settings set retention.days 14
mild-notify settings unset retention.days

mild-notify suppressions list [--channel email] [--limit 100]
mild-notify suppressions add email ada@example.com [--reason manual] [--detail "asked by phone"]
mild-notify suppressions remove email ada@example.com

mild-notify cors list
mild-notify cors add https://app.example.com [--organization <uuid>] [--note "web app"]
mild-notify cors remove https://app.example.com

mild-notify retention run [--days 30]

mild-notify messages list [--id <uuid>] [--recipient <address>] [--channel email|whatsapp|inbox]
                          [--status pending|sent|failed|suppressed|opted-out]
                          [--organization <uuid>] [--from 2026-11-01] [--to 2026-11-30]
                          [--limit 100] [--before <uuid>] [--json]
mild-notify messages trace <message id> [--json]
mild-notify messages replay <message id>
```

`--from` and `--to` take a day (`2026-11-01`, the whole day for `--to`) or a
time (`2026-11-01T08:00:00Z`). `mild-notify <command> --help` describes each
one.

## Several instances

Run as many instances as you like against one PostgreSQL database:

- workers claim messages with leases, so each message is handled by one
  instance at a time;
- live inbox events and settings changes travel over PostgreSQL
  `LISTEN/NOTIFY`;
- startup migrations take an advisory lock;
- settings, suppressions, preferences and CORS origins are read from the
  database; circuit breakers are per instance.

SQLite is for one instance: development and small installs.

## Deploying with systemd

```ini
[Unit]
Description=mild-notify (notifications: outbox workers, inbox API, webhooks)
After=network-online.target postgresql.service
Wants=network-online.target

[Service]
User=mild-notify
Group=mild-notify
WorkingDirectory=/var/lib/mild-notify
# DATABASE_URL, MILD_ENCRYPTION_KEY, MILD_INBOX_JWT_SECRET, provider secrets
EnvironmentFile=/etc/mild-notify/env
Environment=RUST_LOG=info
ExecStart=/usr/local/bin/mild-notify
KillSignal=SIGTERM
TimeoutStopSec=30
Restart=on-failure
RestartSec=2
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/mild-notify

[Install]
WantedBy=multi-user.target
```

```sh
sudo install -m 0755 ~/.cargo/bin/mild-notify /usr/local/bin/mild-notify
sudo useradd --system --home /var/lib/mild-notify --create-home mild-notify
sudo install -d -m 0750 -o root -g mild-notify /etc/mild-notify
sudo install -m 0640 -o root -g mild-notify env.production /etc/mild-notify/env
sudo cp mild-notify.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now mild-notify
journalctl -u mild-notify -f
```

Check it with `curl http://127.0.0.1:8080/healthz`.

## The service inside your own program

[`server::run`](crate::server::run) is the whole service, as the binary runs
it. [`server::build`](crate::server::build) gives you its parts to run
yourself: the HTTP router (merge your own routes into it), the workers, and
the background jobs.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
use std::sync::Arc;

use mild_notify::server::{self, ServerConfig};
use mild_notify::{Env, Templates};

let env = Env::from_pairs([
    ("MILD_ENCRYPTION_KEY", "bWFkZS11cC1rZXktZm9yLWRvY3Mtb25seS0zMmJ5dGU="),
    ("MILD_INBOX_JWT_SECRET", "a-secret-of-at-least-thirty-two-bytes!"),
]); // Env::process() in production
let db = mild_notify::db::connect("sqlite::memory:").await?;
server::migrate(&db).await?;
let config = ServerConfig::from_env(&env)?;
let service = server::build(&env, db, Arc::new(Templates::load()?), &config).await?;

let (stop, stopped) = tokio::sync::watch::channel(false);
let background = service.spawn_background(stopped.clone());
let workers: Vec<_> = service.workers.into_iter().map(|worker| {
    let mut stopped = stopped.clone();
    tokio::spawn(async move {
        worker.run(async move { let _ = stopped.wait_for(|s| *s).await; }).await
    })
}).collect();

let app = service.router.route("/hello", axum::routing::get(|| async { "your routes too" }));
let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
let url = format!("http://{}", listener.local_addr()?);
tokio::spawn(async move { axum::serve(listener, app).await });

let health = reqwest::get(format!("{url}/healthz")).await?.text().await?;
assert_eq!(health, r#"{"status":"ok"}"#);

service.hub.close(); // ends live streams
stop.send(true)?;    // stops the workers and background jobs
for task in workers.into_iter().chain(background) {
    task.await?;
}
# Ok(()) }
```
