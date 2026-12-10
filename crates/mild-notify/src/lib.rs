#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

pub mod cors;
pub mod crypto;
pub mod db;
pub mod entity;
pub mod gate;
pub mod guide;
pub mod inbox;
pub mod mask;
pub mod migration;
pub mod preferences;
pub mod provider;
pub mod replay;
pub mod retention;
pub mod send;
pub mod server;
pub mod settings;
pub mod suppression;
pub mod templates;
pub mod trace;
pub mod webhook;
pub mod worker;

mod error;

pub use crypto::BodyCipher;
pub use entity::{Channel, DeliveryStatus, MessageStatus};
pub use error::Error;
pub use provider::{
    BreakerConfig, Delivered, Env, FileProvider, OutgoingMessage, PoolConfig, Provider,
    ProviderError, ProviderPool, ResendProvider, SmtpProvider, WhatsAppProvider,
};
pub use replay::{ReplayOutcome, replay};
pub use send::{Notification, SendOutcome, send};
pub use templates::{NotificationType, Rendered, TemplateError, Templates};
pub use worker::{Claim, Outcome, RunStats, Worker, WorkerConfig, backoff};

/// Timestamps are stored with microsecond precision (PostgreSQL's), so values
/// read back from either database compare equal to what was written.
pub(crate) fn db_time(t: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    use chrono::SubsecRound;
    t.trunc_subsecs(6)
}
