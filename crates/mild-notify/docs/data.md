# Data: encryption, retention and masking

Message bodies are the template variables: names, links, order numbers,
often personal data. mild-notify stores them encrypted, deletes them after a
retention period, and never shows them, or full addresses, in the delivery
log.

In the examples, `db` is a connection to a database with the tables and `cipher`
a [`BodyCipher`](crate::BodyCipher); their setup (shown in
[Getting started](crate::guide::getting_started)) is left out.

## Encryption at rest

Each body is encrypted with AES-256-GCM under `MILD_ENCRYPTION_KEY` (32
random bytes in base64: `openssl rand -base64 32`). The message id is bound
to the ciphertext, so a body copied onto another message does not open.
[`BodyCipher`](crate::BodyCipher) does the work; [`send()`](crate::send())
seals, workers and the inbox open.

```rust
use mild_notify::{BodyCipher, Env};
use serde_json::json;
use uuid::Uuid;

let cipher = BodyCipher::from_env(&Env::from_pairs([
    ("MILD_ENCRYPTION_KEY", "bWFkZS11cC1rZXktZm9yLWRvY3Mtb25seS0zMmJ5dGU="),
]))?;
let (id, other) = (Uuid::now_v7(), Uuid::now_v7());
let sealed = cipher.seal_json(id, &json!({ "name": "Ada" }));

assert_eq!(cipher.open_json(id, &sealed)?, json!({ "name": "Ada" }));
assert!(cipher.open_json(other, &sealed).is_err()); // bound to its message
# Ok::<(), Box<dyn std::error::Error>>(())
```

The service refuses to start without the key. Keep it like a database
password: anyone with the key and the database can read the bodies, and
without the key nobody can, including you.

### Changing the key

1. Create a new key.
2. Set it as `MILD_ENCRYPTION_KEY` and move the previous one to
   `MILD_ENCRYPTION_OLD_KEYS` (comma-separated if there are several), on every
   instance and for every process that sends or reads messages.
3. Restart them. New bodies use the new key; old bodies still open.
4. Keep the old key listed until retention has deleted every body sealed
   with it (`retention.days` after the change).

```rust
use mild_notify::{BodyCipher, Env};
use serde_json::json;
use uuid::Uuid;

let old = "b2xkLWtleS1mb3ItZG9jcy1vbmx5LWp1c3QtMzJieXQ=";
let new = "bmV3LWtleS1mb3ItZG9jcy1vbmx5LWp1c3QtMzJieXQ=";
let before = BodyCipher::from_env(&Env::from_pairs([("MILD_ENCRYPTION_KEY", old)]))?;
let after = BodyCipher::from_env(&Env::from_pairs([
    ("MILD_ENCRYPTION_KEY", new),
    ("MILD_ENCRYPTION_OLD_KEYS", old),
]))?;

let id = Uuid::now_v7();
let sealed_before = before.seal_json(id, &json!({ "name": "Ada" }));
assert_eq!(after.open_json(id, &sealed_before)?, json!({ "name": "Ada" }));
# Ok::<(), Box<dyn std::error::Error>>(())
```

Recipient search uses a keyed hash of the address derived from the key;
searches match hashes under the current and the old keys.

## Retention

Every hour the service deletes the bodies of messages older than
`retention.days` (default 30), except messages still queued:

```sh
mild-notify settings set retention.days 14
mild-notify retention run              # now, instead of waiting for the hour
mild-notify retention run --days 7     # with another period, once
```

What stays: the message (type, channel, status, dates), every delivery
attempt with the provider's answer and error, and inbox items (titled by
their type, without a body). The stored address is masked. The message can
still be found by its full address (through the keyed hash) and traced;
it can no longer be replayed, since its content is gone.

```rust
# #[tokio::main] async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let db = mild_notify::db::connect("sqlite::memory:").await?;
# mild_notify::server::migrate(&db).await?;
# let cipher = mild_notify::BodyCipher::new(&[7; 32], &[]);
use chrono::{Duration, Utc};
use mild_notify::trace::{MessageFilter, find_messages};
use mild_notify::{Channel, MessageStatus, Notification, retention, send, suppression};
use serde_json::json;
use uuid::Uuid;

// A message that was not sent (the address is suppressed), so not queued.
suppression::add(&db, Channel::Email, "ada@example.com", suppression::MANUAL, "docs",
    None, Utc::now()).await??;
send(&db, &cipher, Notification::new(Uuid::now_v7(), Uuid::now_v7(), Channel::Email,
    "welcome", "ada@example.com", "welcome-ada").variables(json!({ "name": "Ada" }))).await?;

// Forty days later, with the default 30 days of retention:
let later = Utc::now() + Duration::days(40);
assert_eq!(retention::run(&db, &cipher, 30, later).await?, 1);

let found = find_messages(&db, &cipher, &MessageFilter {
    recipient: Some("ada@example.com".into()),
    ..Default::default()
}).await?;
assert_eq!(found[0].status, MessageStatus::Suppressed);
assert!(found[0].body_deleted_at.is_some());
# Ok(()) }
```

## Masking

The delivery log, the trace, the CLI and provider answers stored with an
attempt never show a full address: [`mask`](crate::mask) keeps enough to
tell addresses apart.

```rust
use mild_notify::{Channel, mask};

assert_eq!(mask::email("ada@example.com"), "a***@e***.com");
assert_eq!(mask::phone("+62 812-3456-7890"), "+62*******7890");
assert_eq!(mask::recipient(Channel::WhatsApp, "+62 812-3456-7890"), "+62*******7890");

// Provider answers often repeat the number; it is scrubbed before storing.
let answer = r#"{"contacts":[{"input":"+6281234567890","wa_id":"6281234567890"}]}"#;
let stored = mask::scrub(answer, Channel::WhatsApp, "+62 812-3456-7890");
assert!(!stored.contains("81234567890"));
```

Two places show full addresses on purpose: the suppression list (an
operator must see what is blocked to unblock it) and what providers receive.
