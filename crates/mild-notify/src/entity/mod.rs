//! SeaORM entities for the `notify_*` tables.

/// Allowed browser origins.
pub mod cors_origin;
/// Delivery attempts.
pub mod delivery;
/// In-app inbox items.
pub mod inbox;
/// Messages.
pub mod message;
/// Quiet-hour waits and replays.
pub mod message_event;
/// The outbox: messages still to deliver.
pub mod outbox;
/// User preferences.
pub mod preference;
/// User quiet hours.
pub mod quiet_hours;
/// Shared settings.
pub mod setting;
/// The suppression list.
pub mod suppression;

use sea_orm::entity::prelude::*;

/// How a message reaches its recipient. Stored as text in `notify_messages.channel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(32))")]
pub enum Channel {
    /// Email, through Resend, SMTP or files. The recipient is an email address.
    #[sea_orm(string_value = "email")]
    Email,
    /// WhatsApp template messages, through the Cloud API or files. The recipient is a phone number in international format.
    #[sea_orm(string_value = "whatsapp")]
    WhatsApp,
    /// The in-app inbox (`notify_inbox`). The recipient is the user's id, and
    /// the user sees the message only within the message's organization and unit.
    #[sea_orm(string_value = "inbox")]
    Inbox,
}

impl Channel {
    /// Every channel.
    pub const ALL: [Channel; 3] = [Channel::Email, Channel::WhatsApp, Channel::Inbox];

    /// `email`, `whatsapp` or `inbox`.
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Email => "email",
            Channel::WhatsApp => "whatsapp",
            Channel::Inbox => "inbox",
        }
    }
}

impl std::str::FromStr for Channel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Channel::ALL
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| format!("unknown channel {s:?} (email, whatsapp, inbox)"))
    }
}

impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `notify_messages.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(32))")]
pub enum MessageStatus {
    /// Waiting in the outbox (including between retries).
    #[sea_orm(string_value = "pending")]
    Pending,
    /// A provider accepted it.
    #[sea_orm(string_value = "sent")]
    Sent,
    /// Given up: permanent provider error or out of attempts, or the
    /// provider reported it failed (bounce, WhatsApp `failed`).
    #[sea_orm(string_value = "failed")]
    Failed,
    /// Not sent: the recipient is on the suppression list.
    #[sea_orm(string_value = "suppressed")]
    Suppressed,
    /// Not sent: the user turned this channel or type off.
    #[sea_orm(string_value = "opted_out")]
    OptedOut,
}

/// `notify_deliveries.status`, one row per provider call. A successful call
/// starts at `sent`; the provider's status reports move it on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(32))")]
pub enum DeliveryStatus {
    /// The provider accepted the message.
    #[sea_orm(string_value = "sent")]
    Sent,
    /// The provider reports it reached the recipient's device or inbox.
    #[sea_orm(string_value = "delivered")]
    Delivered,
    /// The provider reports the recipient read it.
    #[sea_orm(string_value = "read")]
    Read,
    /// The call failed, or the provider later reported a failure.
    #[sea_orm(string_value = "failed")]
    Failed,
    /// No provider was called: the recipient is on the suppression list.
    /// `error` says why it is there.
    #[sea_orm(string_value = "suppressed")]
    Suppressed,
    /// No provider was called: the user turned this channel or type off.
    /// `error` says which preference.
    #[sea_orm(string_value = "opted_out")]
    OptedOut,
}

impl DeliveryStatus {
    /// Progress of a delivery. A status report is applied only if it
    /// moves the rank up, so a late or repeated report never moves a
    /// delivery backwards. `read` and `failed` are both final.
    pub fn rank(self) -> u8 {
        match self {
            DeliveryStatus::Sent => 1,
            DeliveryStatus::Delivered => 2,
            DeliveryStatus::Read
            | DeliveryStatus::Failed
            | DeliveryStatus::Suppressed
            | DeliveryStatus::OptedOut => 3,
        }
    }

    /// Statuses a delivery may move to `self` from.
    pub fn predecessors(self) -> Vec<DeliveryStatus> {
        use sea_orm::Iterable;
        DeliveryStatus::iter()
            .filter(|s| s.rank() < self.rank())
            .collect()
    }
}
