# Examples

Runnable programs in the crate's `examples/` folder. Run them from the
crate's source (a checkout of the repository, or the unpacked crate): each
is `cargo run --example <name>`. None needs a provider account: they deliver
through the file provider, into a folder.

| example | shows |
|---|---|
| `quickstart` | send in a transaction, deliver, trace: the README's program |
| `custom_provider` | your own provider, failover to the next one, the circuit breaker |
| `outbox_demo` | a rolled-back transaction sends nothing; idempotency across runs |
| `inbox_live` | the in-app inbox live in a browser: two users, messages appearing without a reload |
| `inbox_live_check` | a headless-browser check of `inbox_live` |

## quickstart

```sh
cargo run --example quickstart
```

Sends a welcome email to `ada@example.com` in a transaction (in-memory
SQLite), runs one worker round with the file provider, prints the trace and
the email:

```text
delivered: 1
sent to mild-notify: welcome by email to a***@e***.com
attempt 1: file accepted it (id 01a203ed-9588-7180-b40a-1ef1640c330f.eml)
final status: sent

the email: /tmp/mild-notify-quickstart/01a203ed-9588-7180-b40a-1ef1640c330f.eml

From: mild-notify <noreply@localhost>
To: ada@example.com
Subject: Welcome, Ada!
...
Hi Ada,

Your account is ready. Thanks for joining us.
```

## custom_provider

```sh
cargo run --example custom_provider
```

A provider named `postmark` that is down sits in front of the file provider,
with a circuit breaker that opens after 3 failures. Five emails: the first
three try `postmark`, fail over and are delivered by the file provider;
then the circuit is open and the last two go straight to the file provider.

```text
delivered 5 of 5; postmark was called 3 times

u***@e***.com:
  sent to mild-notify: welcome by email to u***@e***.com
  attempt 1: postmark failed: transient: postmark: connection refused
  attempt 1: file accepted it (id 01a203ed-b472-716c-bb9a-2c71e0f52132.eml)
  final status: sent

u***@e***.com:
  sent to mild-notify: welcome by email to u***@e***.com
  attempt 1: file accepted it (id 01a203ed-b48e-7607-b452-76ade66e93b7.eml)
  final status: sent
```

## outbox_demo

```sh
cargo run --example outbox_demo
```

Uses `DATABASE_URL`, or SQLite `./mild_notify.db`, and writes to
`./outbox/` (both in the folder you run it from). It sends one email in a
transaction it rolls back and one in a transaction it commits, then runs a
worker round: only the committed one appears in `./outbox/`. Its
idempotency keys are fixed, so a second run enqueues nothing new.

```text
rolled back: Enqueued(01a203f1-1212-72f3-be1e-e01dad3a69c0)
committed:   Enqueued(01a203f1-1216-7263-9b3a-9806fa42d23b)
worker:      RunStats { claimed: 1, sent: 1, retried: 0, failed: 0, lease_lost: 0, skipped: 0, suppressed: 0, opted_out: 0, deferred: 0 }
outbox/ contains 1 file(s):
  01a203f1-1216-7263-9b3a-9806fa42d23b.eml
rolled-back message files: 0
committed message files:   1
```

## inbox_live

```sh
cargo run --example inbox_live
# open http://127.0.0.1:8090
```

The real service plus a demo page with two inboxes side by side, Ada's and
Bob's, each with its own event stream. "Send" queues an inbox message
through `send()` and the outbox, as your application would, and it appears
in that user's inbox without a reload, and only there. The database is
`target/inbox_demo.db` unless `DATABASE_URL` is set; `MILD_HTTP_ADDR`
changes the address.

## inbox_live_check

```sh
cargo run --example inbox_live            # in one terminal
cargo run --example inbox_live_check      # in another
```

Drives headless Chromium (set `CHROME=/path/to/chrome`, otherwise a
Playwright or system Chromium is used) through the demo page: sends a
message from the page and one from outside, checks each appears in the
right inbox only and the page never reloads, and saves a screenshot to
`target/inbox-live.png`.

## More in the repository

- `starter/`: the whole service with HTML pages to send test messages, read
  the inbox, search and trace the delivery log, replay, and set
  preferences and quiet hours (`cargo run -p starter`, then
  `http://localhost:3000`).
- The guide's own examples: every Rust block in these chapters runs as a
  test.
