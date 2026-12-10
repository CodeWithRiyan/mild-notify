//! The guide: how to use mild-notify, chapter by chapter.
//!
//! Every Rust example in these chapters is compiled and run as a test
//! (`cargo test --doc`), so what you read here works as written.
//! Most examples leave out the setup of `db` (a database connection with
//! the tables) and `cipher` (a [`BodyCipher`](crate::BodyCipher)), shown in
//! [`getting_started`].
//!
//! 1. [`getting_started`]: install, create the tables, send, deliver, look at the log
//! 2. [`sending`]: notifications, channels, types and templates, idempotency, outcomes
//! 3. [`delivery`]: workers, retries, providers, failover, your own provider
//! 4. [`tracking`]: webhooks, statuses, suppression list, delivery log, replay
//! 5. [`users`]: preferences, quiet hours, the in-app inbox API
//! 6. [`data`]: encryption, key rotation, retention, masking
//! 7. [`service`]: the binary: configuration, settings, HTTP routes, CLI, several instances, deployment
//! 8. [`structure`]: modules, tables, the life of a message
//! 9. [`examples`]: runnable programs

#[doc = include_str!("../docs/getting-started.md")]
pub mod getting_started {}

#[doc = include_str!("../docs/sending.md")]
pub mod sending {}

#[doc = include_str!("../docs/delivery.md")]
pub mod delivery {}

#[doc = include_str!("../docs/tracking.md")]
pub mod tracking {}

#[doc = include_str!("../docs/users.md")]
pub mod users {}

#[doc = include_str!("../docs/data.md")]
pub mod data {}

#[doc = include_str!("../docs/service.md")]
pub mod service {}

#[doc = include_str!("../docs/structure.md")]
pub mod structure {}

#[doc = include_str!("../docs/examples.md")]
pub mod examples {}
