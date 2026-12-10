//! The in-app inbox: messages on the `inbox` channel, stored in
//! `notify_inbox`, listed and marked read over HTTP, and pushed live to the
//! user's open pages with server-sent events.
//!
//! A user only ever sees messages of their own organization and unit. The
//! caller's token names the user, organization and unit, and every query and
//! every pushed event is filtered on all three.

mod auth;
mod hub;
mod provider;
mod routes;
pub mod store;

pub use auth::{AuthError, Claims, InboxAuth};
pub use hub::{ConfigReload, INBOX_CHANNEL, InboxEvent, InboxHub, Scope, listen};
pub use provider::InboxProvider;
pub use routes::{InboxState, router};
