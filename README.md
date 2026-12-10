# mild-notify

Notifications for applications: email (Resend, SMTP), WhatsApp (Cloud API)
and an in-app inbox, sent through a transactional outbox with retries,
failover, delivery tracking, user preferences and quiet hours. A Rust
library and a ready-to-run service with an operator CLI.

- **What it is and how to use it**: [`crates/mild-notify/README.md`](crates/mild-notify/README.md),
  the crate's page on crates.io.
- **The guide** (getting started, every feature, configuration, structure,
  examples): the chapters are in [`crates/mild-notify/docs/`](crates/mild-notify/docs/);
  read them as API documentation, with working links:

  ```sh
  cargo doc -p mild-notify --no-deps --open     # then open mild_notify::guide
  ```

## Try it

```sh
cargo run -p starter                       # http://localhost:3000
```

[`starter/`](starter/README.md) runs the whole service on this computer
(SQLite, the file provider writing to `starter/outbox/`) with plain HTML
pages to send test messages, read the inbox, view the delivery log (trace,
replay) and set preferences and quiet hours.

## Repository

| path | |
|---|---|
| `crates/mild-notify/` | the crate: library, `mild-notify` binary, templates, guide (`docs/`), examples, tests |
| `starter/` | local playground with HTML pages (not published) |
| `deploy/mild-notify.service` | systemd unit |
| `.env.example` | the environment a service instance needs: secrets and per-instance values |
| `dev-db.sh` | local PostgreSQL and Redis for development, in `./.dev-db` |
| `ci.sh` | formatting, lints, tests on SQLite and PostgreSQL, doc tests |

## Develop

```sh
./dev-db.sh                                 # local PostgreSQL + Redis in ./.dev-db
cargo nextest run --locked --workspace      # SQLite in memory
MILD_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:54329/mild_notify_test ./ci.sh
```

`ci.sh` (or `bash ci.sh`, `sh ci.sh`) runs fmt, clippy, the tests
(mild-notify and the starter) on SQLite and on PostgreSQL, the doc tests,
and builds the API documentation with warnings as errors. It writes
everything to `target/ci.log` too; on a failure the last lines name the
step, and every failing test is listed. Migrations are history: add a new
one, never edit one that ran (`crates/mild-notify/src/migration/mod.rs`
lists the decisions).

The documentation is tested: every Rust example in the README and the
guide runs as a doc test, and `crates/mild-notify/tests/docs.rs` checks that
every documented command is accepted by the binary (and runs the operator
commands against a fresh database), that the settings and environment
tables match the code, and that every chapter is published.

Live tests call Resend's sandbox and Meta's WhatsApp test number with your
keys (from the environment only; never a file). CI never runs them:

```sh
MILD_LIVE_TESTS=1 cargo nextest run -p mild-notify --features live -E 'binary(live)' --no-capture
```

[`crates/mild-notify/tests/live/README.md`](crates/mild-notify/tests/live/README.md)
lists the variables and what each test sends.

## Release

```sh
./ci.sh                                              # everything green first
cargo package -p mild-notify --list                  # what will be published
cargo publish -p mild-notify --dry-run               # builds the packaged crate on its own
cargo publish -p mild-notify                         # needs `cargo login` with a crates.io token
```

The package holds the library, the binary, the templates, the guide, the
examples, the README and the licenses; the tests stay in the repository, so
`cargo package` warns `ignoring test ...` once per test file. Before the
first release, set `repository` in `crates/mild-notify/Cargo.toml`.
