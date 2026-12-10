# Sending

A notification is one message, of one notification type, to one recipient on
one channel. You build a [`Notification`](crate::Notification) and hand it
to [`send()`](crate::send()) together with your database transaction.

In the examples, `db` is a connection to a database with the tables and `cipher`
a [`BodyCipher`](crate::BodyCipher); their setup (shown in
[Getting started](crate::guide::getting_started)) is left out.

## A notification

```rust
use mild_notify::{Channel, Notification};
use serde_json::json;
use uuid::Uuid;

let (organization, unit, ada) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
let n = Notification::new(
    organization,            // your tenant
    unit,                    // a part of it: a shop, a branch, a team
    Channel::Email,          // Email, WhatsApp or Inbox
    "order_shipped",         // the notification type
    "ada@example.com",       // the recipient, in the channel's format
    "order-1042-shipped",    // idempotency key
)
.user(ada)                   // optional: her preferences and quiet hours apply
.locale("id-ID")             // optional, default "en"
.variables(json!({
    "name": "Ada",
    "order_number": "INV-1042",
    "tracking_url": "https://example.com/track/INV-1042",
}));
assert_eq!(n.locale, "id-ID");
```

| field | meaning |
|---|---|
| organization, unit | who the message belongs to. The inbox shows a user only the messages of the organization and unit in their token; the delivery log can be filtered by organization. |
| channel | [`Channel::Email`](crate::Channel::Email), [`Channel::WhatsApp`](crate::Channel::WhatsApp) or [`Channel::Inbox`](crate::Channel::Inbox) |
| type | one of the notification types below |
| recipient | email: an address (`Ada <ada@example.com>` works); WhatsApp: a phone number in international format (`+62 812-3456-7890`); inbox: the user's id (a UUID) |
| idempotency key | your key for "this message"; see [Idempotency](#idempotency) |
| user | the user the message is for, if you know it: their [preferences and quiet hours](crate::guide::users) apply. An inbox message is always for its recipient. |
| locale | a language tag such as `id-ID` or `en`; picks the template language |
| variables | a JSON object with exactly the variables the type declares. Stored encrypted. |

## Notification types and templates

The types are a catalog compiled into the crate
([`templates::NOTIFICATION_TYPES`](crate::templates::NOTIFICATION_TYPES)):

| type | variables | channels | urgent |
|---|---|---|---|
| `welcome` | `name` | email, whatsapp, inbox | no |
| `password_reset` | `name`, `reset_url`, `expires_minutes` | email | yes |
| `order_shipped` | `name`, `order_number`, `tracking_url` | email, whatsapp, inbox | no |

*Urgent* types are not held back by the user's quiet hours (a reset link
that waits until morning is useless). Every variable must be given, and no
others; `send()` refuses the notification otherwise.

Each type has one template per channel and language, in
`templates/<type>/<channel>.<language>.jinja` (MiniJinja syntax). Languages
are `en` and `id`; a message's locale picks one (`id-ID` → `id`,
`en-GB` → `en`), and any other language gets `en`:

```rust
use mild_notify::templates::resolve_locale;

assert_eq!(resolve_locale("id-ID"), "id");
assert_eq!(resolve_locale("en_GB"), "en");
assert_eq!(resolve_locale("fr-FR"), "en");
```

- Email templates have a `subject` and a `body` block; emails are sent as
  plain text.
- Inbox templates have a `title` and a `body` block.
- WhatsApp templates are the message text. Business-initiated WhatsApp
  messages must use templates approved by Meta, so what is sent to Meta is
  the template's *name* (the type), *language* (`en` or `id`) and the
  variables as named parameters; the local text is what the delivery log
  and the file provider show. Register templates with the same names,
  languages and parameter names in your WhatsApp Business account.

[`Templates::load`](crate::Templates::load) compiles and test-renders every
template at startup; a broken template is an error there, never a failed
delivery. You can render one yourself to see what a user gets:

```rust
use mild_notify::{Channel, Templates};
use serde_json::json;

let templates = Templates::load()?;
let email = templates.render(
    "welcome",
    Channel::Email,
    "id-ID",
    &json!({ "name": "Ada" }),
)?;
assert_eq!(email.subject.as_deref(), Some("Selamat datang, Ada!"));
println!("{}", email.body);
# Ok::<(), mild_notify::TemplateError>(())
```

**Adding a type or a language** means changing the crate: add the type to
`templates/catalog.rs`, write its template files for every channel and
language, and list them in `BUNDLED` there. `Templates::load()` refuses to
start if any of these disagree. The catalog cannot be extended from your
application today.

## send() and your transaction

[`send()`](crate::send()) writes the message and its outbox row through the
connection or transaction you give it. Workers only see the outbox row once
that transaction commits, so:

- commit: the message is delivered (at least once);
- roll back: it is as if `send()` was never called, nothing is sent.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Notification, send};
use mild_notify::entity::message;
use sea_orm::{EntityTrait, PaginatorTrait, TransactionTrait};
use serde_json::json;
use uuid::Uuid;

let welcome = Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::Email,
    "welcome", "ada@example.com", "welcome-ada")
    .variables(json!({ "name": "Ada" }));

let tx = db.begin().await?;
send(&tx, &cipher, welcome).await?;
tx.rollback().await?; // say the signup failed

assert_eq!(message::Entity::find().count(&db).await?, 0); // nothing to send
# Ok(()) }
```

`send()` never breaks your transaction: it works inside a savepoint, and a
duplicate key is not a database error.

## Idempotency

Within an organization and channel, one idempotency key is one message.
Sending the same key again returns
[`SendOutcome::Duplicate`](crate::SendOutcome::Duplicate) with the first
message's id and writes nothing, so retrying a request or a job is safe.
Choose keys that name the event: `order-1042-shipped`, `reset-<token id>`.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Notification, SendOutcome, send};
use serde_json::json;
use uuid::Uuid;

let org = Uuid::now_v7();
let shipped = || {
    Notification::new(org, Uuid::now_v7(), Channel::Email, "order_shipped",
        "ada@example.com", "order-1042-shipped")
        .variables(json!({ "name": "Ada", "order_number": "INV-1042",
                           "tracking_url": "https://example.com/track/INV-1042" }))
};

let first = send(&db, &cipher, shipped()).await?;
let again = send(&db, &cipher, shipped()).await?;
assert_eq!(again, SendOutcome::Duplicate(first.message_id()));
# Ok(()) }
```

(A plain connection works too, as above: `send()` then uses its own
transaction.) The provider gets the key as well: Resend receives the message
id as its `Idempotency-Key`, so a retry after a lost answer is not sent twice.

## What send() returns

| outcome | meaning |
|---|---|
| `Enqueued(id)` | stored and queued; a worker delivers it |
| `Duplicate(id)` | this key was sent before; `id` is that message |
| `Suppressed { message_id, reason }` | the address is on the [suppression list](crate::guide::tracking); stored as `suppressed`, not sent |
| `OptedOut { message_id, reason }` | the user turned this type or channel off ([preferences](crate::guide::users)); stored as `opted_out`, not sent |

Every outcome has a message id
([`SendOutcome::message_id`](crate::SendOutcome::message_id)), so every
notification can be traced, including the ones that were not sent:

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Notification, SendOutcome, preferences, send};
use serde_json::json;
use uuid::Uuid;

let ada = Uuid::now_v7();
preferences::set(&db, ada, Channel::Email, "welcome", false).await??;

let outcome = send(&db, &cipher,
    Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::Email, "welcome",
        "ada@example.com", "welcome-ada")
        .user(ada)
        .variables(json!({ "name": "Ada" }))).await?;

match outcome {
    SendOutcome::OptedOut { reason, .. } => {
        assert_eq!(reason, "opted out: the user turned off welcome on email")
    }
    other => panic!("{other:?}"),
}
# Ok(()) }
```

## Errors

[`send()`](crate::send()) returns [`Error::Invalid`](crate::Error::Invalid)
for a notification that can never be sent, before writing anything: an
unknown type, a channel the type does not support, missing or unknown
variables, an empty recipient, an inbox recipient that is not a user id, an
empty or too long key (over 255 bytes). Database problems are
[`Error::Db`](crate::Error::Db).

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use mild_notify::{Channel, Error, Notification, send};
use uuid::Uuid;

let reset_by_whatsapp = Notification::new(Uuid::now_v7(), Uuid::now_v7(),
    Channel::WhatsApp, "password_reset", "+62 812-3456-7890", "reset-1");
let err = send(&db, &cipher, reset_by_whatsapp).await.unwrap_err();
assert!(matches!(err, Error::Invalid(_)));
assert_eq!(err.to_string(),
    "invalid notification: notification type \"password_reset\" does not support channel whatsapp");
# Ok(()) }
```

Problems that only show up when delivering (a provider rejects the address)
are recorded on the message, not returned by `send()`; see
[Delivery](crate::guide::delivery) and [Tracking](crate::guide::tracking).
