# Users: preferences, quiet hours and the inbox

Three things belong to the person receiving messages: what they want to
receive, when they do not want to be disturbed, and their in-app inbox.
Users manage the first two themselves over the inbox API; your code can too.

In the examples, `db` is a connection to a database with the tables and `cipher`
a [`BodyCipher`](crate::BodyCipher); their setup (shown in
[Getting started](crate::guide::getting_started)) is left out.

## Preferences

Per user, channel and notification type: on or off. No preference means
on. The type `*` ([`preferences::ALL_TYPES`](crate::preferences::ALL_TYPES))
covers every type of a channel, and a specific type wins over it, so "all
email off, but order updates on" works.

A message is checked when it is sent and again just before it is delivered,
so a change applies to messages already queued. A message the user turned
off is stored as `opted_out` with the reason, never sent. Preferences apply
to messages sent with [`Notification::user`](crate::Notification::user)
(and to every inbox message, which is always for its recipient).

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
use mild_notify::{Channel, preferences};
use uuid::Uuid;

let ada = Uuid::now_v7();
preferences::set(&db, ada, Channel::Email, preferences::ALL_TYPES, false).await??;
preferences::set(&db, ada, Channel::Email, "order_shipped", true).await??;

assert_eq!(
    preferences::opted_out(&db, ada, Channel::Email, "welcome").await?.as_deref(),
    Some("opted out: the user turned off all email messages"),
);
assert_eq!(preferences::opted_out(&db, ada, Channel::Email, "order_shipped").await?, None);

// Unknown types and unsupported channels are refused.
let refused = preferences::set(&db, ada, Channel::WhatsApp, "password_reset", false).await?;
assert!(refused.is_err());
# Ok(()) }
```

## Quiet hours

Per user: a window of local time in their time zone (an IANA name such as
`Asia/Jakarta`), which may cross midnight. During it, non-urgent email and
WhatsApp messages wait in the outbox until the window ends; the wait is not
an attempt and shows in the trace as `waiting for quiet hours: until ...`.
Urgent types (`password_reset`) and the inbox, which makes no noise, do not
wait.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
use chrono::{NaiveTime, TimeZone, Utc};
use mild_notify::preferences;
use uuid::Uuid;

let ada = Uuid::now_v7();
let at = |h| NaiveTime::from_hms_opt(h, 0, 0).unwrap();
preferences::set_quiet_hours(&db, ada, "Asia/Jakarta", at(22), at(7)).await??;

let quiet = preferences::quiet_hours(&db, ada).await?.unwrap();
// 23:30 in Jakarta (UTC+7) is 16:30 UTC: quiet until 07:00 local, 00:00 UTC.
let night = Utc.with_ymd_and_hms(2026, 11, 21, 16, 30, 0).unwrap();
assert_eq!(preferences::quiet_until(&quiet, night),
           Some(Utc.with_ymd_and_hms(2026, 11, 22, 0, 0, 0).unwrap()));

preferences::clear_quiet_hours(&db, ada).await?;
# Ok(()) }
```

## The in-app inbox

Send on [`Channel::Inbox`](crate::Channel::Inbox) with the user's id as the
recipient. The inbox provider stores the item; the user sees it only within
the message's organization and unit.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Notification, send};
use serde_json::json;
use uuid::Uuid;

let (org, unit, ada) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
send(&db, &cipher, Notification::new(org, unit, Channel::Inbox, "order_shipped",
    ada.to_string(), "order-1042-shipped-inbox")
    .variables(json!({ "name": "Ada", "order_number": "INV-1042",
                       "tracking_url": "https://example.com/track/INV-1042" }))).await?;
# Ok(()) }
```

### Tokens

The inbox API has no login of its own. The application your users log in
to gives each page a short-lived JSON Web Token, signed with HS256 and the
secret the service has as `MILD_INBOX_JWT_SECRET` (at least 32 bytes), with
these claims:

```json
{ "sub": "<user id>", "org": "<organization id>", "unit": "<unit id>", "exp": 1795300000 }
```

Any JWT library mints it. From Rust, [`InboxAuth`](crate::inbox::InboxAuth)
does:

```rust
use chrono::{Duration, Utc};
use mild_notify::Env;
use mild_notify::inbox::{Claims, InboxAuth};
use uuid::Uuid;

let auth = InboxAuth::from_env(&Env::from_pairs([
    ("MILD_INBOX_JWT_SECRET", "a-secret-of-at-least-thirty-two-bytes!"),
]))?;
let token = auth.issue(&Claims {
    user_id: Uuid::now_v7(),
    organization_id: Uuid::now_v7(),
    unit_id: Uuid::now_v7(),
    expires_at: Utc::now() + Duration::minutes(15),
});
assert_eq!(auth.verify(&token, Utc::now())?.expires_at.timestamp() > 0, true);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Send it as `Authorization: Bearer <token>`. Browsers' `EventSource` cannot
set headers, so the event stream also takes `?access_token=<token>`; keep
tokens short-lived, since query strings can end up in logs.

### HTTP API

Served by the service when `MILD_INBOX_JWT_SECRET` is set. Every route only
ever sees the caller's own items and preferences.

| request | answer |
|---|---|
| `GET /inbox?limit=50&before=<item id>&unread=true` | `{ "items": [...], "next_before": <id or null> }`, newest first |
| `GET /inbox/unread-count` | `{ "unread": 3 }` |
| `POST /inbox/{id}/read` | `{ "id": ..., "read_at": ... }`, 404 if not the caller's |
| `POST /inbox/read-all` | `{ "marked": 3 }` |
| `GET /inbox/stream` | server-sent events, below |
| `GET /preferences` | `{ "preferences": [{ "channel", "type", "enabled" }], "quiet_hours": { "time_zone", "starts_at", "ends_at" } or null }` |
| `PUT /preferences` | body `{ "channel": "email", "type": "welcome" or "*", "enabled": false }`; answers like `GET` |
| `PUT /preferences/quiet-hours` | body `{ "time_zone": "Asia/Jakarta", "starts_at": "22:00", "ends_at": "07:00" }`; answers like `GET` |
| `DELETE /preferences/quiet-hours` | 204 |

An item:

```json
{
  "id": "01a203ab-6920-7261-b239-c05647ecd57a",
  "message_id": "01a203ab-6900-7206-b68a-160b0dc7db01",
  "type": "order_shipped",
  "title": "Order INV-1042 has shipped",
  "body": "Your order is on its way. Track it: https://example.com/track/INV-1042",
  "variables": { "name": "Ada", "order_number": "INV-1042", "tracking_url": "https://example.com/track/INV-1042" },
  "body_deleted": false,
  "locale": "en",
  "created_at": "2026-11-22T14:31:34.944214+00:00",
  "read_at": null
}
```

After retention deleted a message's body, its item stays: the title is the
type, `body` is empty, `variables` is `null` and `"body_deleted": true`. Errors are
`{ "error": "..." }` with 400, 401 or 404.

```sh
curl -H "Authorization: Bearer $TOKEN" https://notify.example.com/inbox/unread-count
curl -X PUT -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
     -d '{"channel":"email","type":"welcome","enabled":false}' https://notify.example.com/preferences
```

### Live updates

`GET /inbox/stream` is a server-sent event stream. Events:

| event | data |
|---|---|
| `message` | a new item (same JSON as the list); the event id is the item id |
| `unread` | `{ "count": n }`, when the stream opens and whenever it changes |
| `resync` | events were lost (a slow connection); fetch the list again |

On reconnect the browser sends the last event id and gets the items it
missed. The stream ends when the token expires: reconnect with a new one.

```js
const events = new EventSource(`https://notify.example.com/inbox/stream?access_token=${token}`);
events.addEventListener("message", (e) => showItem(JSON.parse(e.data)));
events.addEventListener("unread", (e) => showBadge(JSON.parse(e.data).count));
events.addEventListener("resync", () => reloadList());
```

On PostgreSQL, events travel between instances (`LISTEN/NOTIFY`): a page
connected to any instance sees messages delivered by any instance.

### Browser origins (CORS)

Pages on other origins may call the API only if their origin is allowed.
The list is in the database, shared by every instance:

```sh
mild-notify cors add https://app.example.com --note "customer web app"
mild-notify cors list
mild-notify cors remove https://app.example.com
```

### The API in your own server

The routes are an axum 0.8 [`Router`](axum::Router), so you can serve them
from your own application instead of the service (`cargo add axum@0.8`; the
example calls them with `reqwest`):

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
use std::sync::Arc;

use chrono::{Duration, Utc};
use mild_notify::inbox::{self, Claims, InboxAuth, InboxHub, InboxState};
use mild_notify::{BodyCipher, Env, Templates};
use uuid::Uuid;

let auth = InboxAuth::from_env(&Env::from_pairs([
    ("MILD_INBOX_JWT_SECRET", "a-secret-of-at-least-thirty-two-bytes!"),
]))?;
let token = auth.issue(&Claims { user_id: Uuid::now_v7(), organization_id: Uuid::now_v7(),
    unit_id: Uuid::now_v7(), expires_at: Utc::now() + Duration::minutes(15) });

let app = axum::Router::new().merge(inbox::router(InboxState {
    db: db.clone(),
    templates: Arc::new(Templates::load()?),
    cipher: Arc::new(BodyCipher::new(&[7; 32], &[])),
    hub: InboxHub::for_database(&db), // also the hub your InboxProvider publishes to
    auth: Arc::new(auth),
}));
let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
let url = format!("http://{}", listener.local_addr()?);
tokio::spawn(async move { axum::serve(listener, app).await });

let client = reqwest::Client::new();
let unread = client.get(format!("{url}/inbox/unread-count")).bearer_auth(&token)
    .send().await?.text().await?;
assert_eq!(unread, r#"{"unread":0}"#);

let answer = client.put(format!("{url}/preferences")).bearer_auth(&token)
    .header("content-type", "application/json")
    .body(r#"{"channel":"email","type":"welcome","enabled":false}"#)
    .send().await?.text().await?;
assert_eq!(answer, r#"{"preferences":[{"channel":"email","enabled":false,"type":"welcome"}],"quiet_hours":null}"#);

let no_token = client.get(format!("{url}/inbox")).send().await?;
assert_eq!(no_token.status(), 401);
# Ok(()) }
```

Give the [`InboxProvider`](crate::inbox::InboxProvider) of your workers the
same [`InboxHub`](crate::inbox::InboxHub), so new items reach open streams;
on PostgreSQL also run [`inbox::listen`](crate::inbox::listen), which the
service does for you.
