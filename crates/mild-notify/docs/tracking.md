# Tracking

What happened to a message: its status, every provider call, what the
providers reported later, and why a message was not sent. This chapter
covers the statuses, the provider webhooks that move them, the suppression
list, the delivery log and replays.

In the examples, `db` is a connection to a database with the tables and `cipher`
a [`BodyCipher`](crate::BodyCipher); their setup (shown in
[Getting started](crate::guide::getting_started)) is left out.

## Statuses

A **message** ([`MessageStatus`](crate::MessageStatus)) is one of:

| status | meaning |
|---|---|
| `pending` | in the outbox: queued, between retries, or waiting for quiet hours |
| `sent` | a provider accepted it |
| `failed` | given up: a permanent error, out of attempts, or the provider reported it failed later (a bounce, WhatsApp `failed`) |
| `suppressed` | not sent: the address is on the suppression list |
| `opted_out` | not sent: the user turned this type or channel off |

Each provider call is a **delivery** ([`DeliveryStatus`](crate::DeliveryStatus)):
it starts at `sent` (accepted) or `failed` (refused), and the provider's
reports move it to `delivered`, then `read`, or to `failed`. Reports only
ever move a delivery forward, so a late or repeated webhook cannot undo one.
`suppressed` and `opted_out` deliveries record a message that was not sent,
with the reason.

## Provider webhooks

Providers report what happened after they accepted a message. The service
receives these reports when their secrets are set:

| route | provider | set |
|---|---|---|
| `GET`/`POST /webhooks/whatsapp` | WhatsApp Cloud API | `WHATSAPP_APP_SECRET`, `WHATSAPP_WEBHOOK_VERIFY_TOKEN` |
| `POST /webhooks/resend/delivery` | Resend: `email.sent`, `email.delivered`, `email.delivery_delayed`, `email.failed` | `RESEND_WEBHOOK_SECRET_DELIVERY` |
| `POST /webhooks/resend/bounce` | Resend: `email.bounced`, `email.suppressed` | `RESEND_WEBHOOK_SECRET_BOUNCE` |
| `POST /webhooks/resend/complaint` | Resend: `email.complained` | `RESEND_WEBHOOK_SECRET_COMPLAINT` |

Every request's signature is checked before its body is read (WhatsApp:
`X-Hub-Signature-256` with the app secret; Resend: Svix signatures with a
5-minute window). A report that arrives before the worker recorded the call
is answered with 503, so the provider sends it again.

**WhatsApp.** In the Meta app's *WhatsApp → Configuration*, set the callback
URL to `https://<your host>/webhooks/whatsapp`, the verify token to your
`WHATSAPP_WEBHOOK_VERIFY_TOKEN`, and subscribe to `messages`. The app
secret is under *App settings → Basic*. Statuses `sent`, `delivered`, `read`
and `failed` are applied; `failed` also fails the message.

**Resend.** In Resend's *Webhooks*, add three endpoints, one per route
above, each subscribed to the events listed for it, and put each endpoint's
signing secret (`whsec_...`) in the matching variable.
`RESEND_WEBHOOK_SECRET` is used for a route without its own secret; a route
with no secret is not served. What each event does:

| event | delivery | message | suppression list |
|---|---|---|---|
| `email.sent`, `email.delivered` | `sent`, `delivered` | | |
| `email.delivery_delayed` | (logged only) | | |
| `email.failed` | `failed` | `failed` | |
| `email.bounced`, permanent | `failed` | `failed` | added, `hard_bounce` |
| `email.bounced`, transient | `failed` | `failed` | |
| `email.suppressed` (Resend refused a suppressed address) | `failed` | `failed` | added, `hard_bounce` or `complaint` |
| `email.complained` | | | added, `complaint` |

For developing against webhooks locally, put a tunnel in front of the
service (cloudflared, ngrok) and give the providers its URL.

## Suppression list

An address on the list is never sent to: [`send()`](crate::send()) stores
the message as `suppressed` without queueing it, and a worker that finds a
queued message's address suppressed meanwhile records it the same way, so no
provider is called and no quota is used. Addresses get on the list from
permanent bounces and complaints (above), or by hand:

```sh
mild-notify suppressions add email ada@example.com --reason manual --detail "asked by phone"
mild-notify suppressions list --channel email
mild-notify suppressions remove email ada@example.com   # send to it again
```

Addresses are compared normalized: email case-insensitively without a
display name, phone numbers by their digits. From code, with
[`suppression`](crate::suppression):

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use chrono::Utc;
use mild_notify::{Channel, Notification, SendOutcome, send, suppression};
use serde_json::json;
use uuid::Uuid;

suppression::add(&db, Channel::Email, "Ada <ADA@example.com>",
    suppression::MANUAL, "support", Some("asked by phone"), Utc::now()).await??;

let outcome = send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(),
    Channel::Email, "welcome", "ada@example.com", "welcome-ada")
    .variables(json!({ "name": "Ada" }))).await?;
assert!(matches!(outcome, SendOutcome::Suppressed { .. }));

assert!(suppression::remove(&db, Channel::Email, "ada@example.com").await?);
# Ok(()) }
```

## The delivery log

Find messages with [`trace::find_messages`](crate::trace::find_messages),
newest first, by any mix of id, organization, recipient, channel, status
and creation dates. The recipient is given as you would write it; it is
found even after retention masked the stored address, through a keyed hash
(so searching needs the encryption key).

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::trace::{MessageFilter, find_messages};
use mild_notify::{Channel, MessageStatus, Notification, send};
use serde_json::json;
use uuid::Uuid;

send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::WhatsApp,
    "welcome", "+62 812-3456-7890", "welcome-ada").variables(json!({ "name": "Ada" }))).await?;

let found = find_messages(&db, &cipher, &MessageFilter {
    recipient: Some("+6281234567890".into()),   // any spelling of the number
    channel: Some(Channel::WhatsApp),
    status: Some(MessageStatus::Pending),
    ..Default::default()
}).await?;
assert_eq!(found.len(), 1);
assert_eq!(found[0].recipient, "+62*******7890"); // masked
# Ok(()) }
```

[`trace::trace`](crate::trace::trace) tells one message's story: when it was
sent to mild-notify, each attempt with its provider, answer and error, what
the provider reported later, waits for quiet hours, replays, the next
attempt if it is still queued, and the final status. It never contains a
message body, and addresses are masked (`a***@e***.com`, `+62*******7890`).

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Notification, send, trace};
use serde_json::json;
use uuid::Uuid;

let id = send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::Email,
    "welcome", "ada@example.com", "welcome-ada").variables(json!({ "name": "Ada" })))
    .await?.message_id();

let t = trace::trace(&db, id).await?.expect("the message exists");
assert_eq!(t.message.final_status, "pending");
assert!(t.timeline[0].event.starts_with("sent to mild-notify: welcome by email to a***@e***.com"));
assert_eq!(t.timeline.last().unwrap().event, "final status: pending");

// The same as JSON, e.g. for your admin pages.
let json = t.to_json();
assert_eq!(json["message"]["recipient"], "a***@e***.com");
# Ok(()) }
```

From a shell, with `DATABASE_URL` like the service (and
`MILD_ENCRYPTION_KEY` for `messages list`):

```sh
mild-notify messages list --recipient "+62 812-3456-7890" --channel whatsapp --status failed --from 2026-11-01 --to 2026-11-30
mild-notify messages list --organization 0193a7c4-0000-7000-8000-000000000001 --limit 20 --json
mild-notify messages trace 01a203ab-5d8f-73be-8eac-c89aa6258689
mild-notify messages trace 01a203ab-5d8f-73be-8eac-c89aa6258689 --json
```

`--status` takes `pending`, `sent`, `failed`, `suppressed` or `opted-out`.
For the next page, pass the last id you got as `--before`.

## Replay

[`replay()`](crate::replay()) sends a `failed`, `suppressed` or `opted_out`
message again: same message, same content, same idempotency key, with the
attempt count continuing. It checks the *current* suppression list and
preferences first: if the address is still suppressed or the user still
opted out, it records that and does not queue the message. Quiet hours
apply when the worker picks it up. A `sent` or `pending` message is refused,
so a replay never sends twice; so is a message whose body retention already
deleted.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::replay::ReplayError;
use mild_notify::{Channel, Notification, ReplayOutcome, preferences, replay, send};
use serde_json::json;
use uuid::Uuid;

let ada = Uuid::now_v7();
preferences::set(&db, ada, Channel::Email, "welcome", false).await??;
let id = send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::Email,
    "welcome", "ada@example.com", "welcome-ada").user(ada)
    .variables(json!({ "name": "Ada" }))).await?.message_id();

// Still turned off: refused, and recorded.
assert!(matches!(replay(&db, id).await?, ReplayOutcome::OptedOut { .. }));

// Turned back on: queued again.
preferences::set(&db, ada, Channel::Email, "welcome", true).await??;
assert_eq!(replay(&db, id).await?, ReplayOutcome::Enqueued);

// Now pending: a second replay is refused.
assert!(matches!(replay(&db, id).await, Err(ReplayError::NotReplayable { .. })));
# Ok(()) }
```

```sh
mild-notify messages replay 01a203ab-5d8f-73be-8eac-c89aa6258689
```

The trace shows every replay: `replay: queued again (was failed)` or
`replay: refused` followed by the reason.
