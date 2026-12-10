//! The notification types this service sends, and their bundled templates.
//!
//! To add a type: add it to [`NOTIFICATION_TYPES`], write
//! `templates/<type>/<channel>.<locale>.jinja` for each of its channels and
//! every locale in [`LOCALES`], and add each file to [`BUNDLED`].
//! `Templates::load()` refuses to start if any of these are out of step.

use super::{NotificationType, Variable};
use crate::entity::Channel;

/// Locales every template exists in. A message in another locale uses
/// [`DEFAULT_LOCALE`].
pub const LOCALES: &[&str] = &["en", "id"];

/// Used for messages whose locale has no templates (e.g. `fr-FR`).
pub const DEFAULT_LOCALE: &str = "en";

const fn var(name: &'static str, sample: &'static str) -> Variable {
    Variable { name, sample }
}

/// Every notification type. See the guide's Sending chapter.
pub const NOTIFICATION_TYPES: &[NotificationType] = &[
    NotificationType {
        name: "welcome",
        variables: &[var("name", "Ada Lovelace")],
        channels: &[Channel::Email, Channel::WhatsApp, Channel::Inbox],
        urgent: false,
    },
    NotificationType {
        name: "password_reset",
        variables: &[
            var("name", "Ada Lovelace"),
            var("reset_url", "https://example.com/reset/8f14e45f"),
            var("expires_minutes", "30"),
        ],
        channels: &[Channel::Email],
        // A reset link that waits until morning is useless.
        urgent: true,
    },
    NotificationType {
        name: "order_shipped",
        variables: &[
            var("name", "Ada Lovelace"),
            var("order_number", "INV-1042"),
            var("tracking_url", "https://example.com/track/INV-1042"),
        ],
        channels: &[Channel::Email, Channel::WhatsApp, Channel::Inbox],
        urgent: false,
    },
];

macro_rules! bundle {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/templates/", $path)))),*]
    };
}

/// Every template file, compiled into the binary: `(path, source)`, with
/// `path` relative to `templates/`.
pub const BUNDLED: &[(&str, &str)] = bundle![
    "welcome/email.en.jinja",
    "welcome/email.id.jinja",
    "welcome/whatsapp.en.jinja",
    "welcome/whatsapp.id.jinja",
    "welcome/inbox.en.jinja",
    "welcome/inbox.id.jinja",
    "password_reset/email.en.jinja",
    "password_reset/email.id.jinja",
    "order_shipped/email.en.jinja",
    "order_shipped/email.id.jinja",
    "order_shipped/whatsapp.en.jinja",
    "order_shipped/whatsapp.id.jinja",
    "order_shipped/inbox.en.jinja",
    "order_shipped/inbox.id.jinja",
];
