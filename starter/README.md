# starter

A local playground for mild-notify: the real service (outbox, workers,
providers, delivery log, inbox API) with plain HTML pages on top. No
JavaScript framework and no build step: the pages are server-rendered HTML
forms.

```sh
cargo run -p starter
# open http://localhost:3000
```

| page | |
|---|---|
| `/send` | send a test message (welcome, password reset, order shipped) to Ada or Bob, by email, WhatsApp or inbox |
| `/my/inbox` | read the in-app inbox of whoever you are (switch Ada/Bob at the top right); mark read |
| `/log` | the delivery log: search by recipient, channel, status, dates; each message's trace (attempts, quiet-hour waits, replays), with a Replay button |
| `/my/preferences` | what the user receives per type and channel, and quiet hours |
| `/outbox` | the files the file provider wrote: `.eml` emails and WhatsApp API requests |

The real HTTP API is served too (`/inbox`, `/preferences`, ...); the home
page shows a token and curl commands to try it.

## What it writes

Everything goes into this folder (both are git-ignored):

- `starter.db`: SQLite, with mild-notify's tables and settings
- `outbox/`: one file per email or WhatsApp message

Delete both to start over. `STARTER_DIR=/some/folder` puts them elsewhere;
`STARTER_ADDR=127.0.0.1:3001` changes the address (default
`127.0.0.1:3000`, reachable from this computer only).

## Secrets

With `MILD_ENCRYPTION_KEY` and `MILD_INBOX_JWT_SECRET` unset, the starter
uses public development values and says so on every page. Fine for trying
things out; never for real data.

## Real providers

Settings are mild-notify's own, stored in `starter.db`, so the CLI changes
them (the starter picks the change up within 30 seconds):

```sh
export DATABASE_URL=sqlite://starter/starter.db
export RESEND_API_KEY=...            # secrets from the environment only
cargo run -p mild-notify -- settings set resend.from "onboarding@resend.dev"
cargo run -p mild-notify -- settings set providers.email resend,file
```

Run the starter with the same `RESEND_API_KEY` in its environment.
