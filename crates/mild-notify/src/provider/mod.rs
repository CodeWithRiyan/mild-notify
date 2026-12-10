//! Delivery providers. The [`Provider`] trait belongs to mild-notify; each
//! transport (files, SMTP, WhatsApp Cloud API, ...) implements it.

mod email;
mod env;
mod file;
mod pool;
mod resend;
mod smtp;
mod whatsapp;

pub use env::{ConfigError, Env};
pub use file::{DEFAULT_OUTBOX_DIR, FileProvider};
pub use pool::{
    Attempt, BreakerConfig, BreakerState, CircuitBreaker, Clock, ManualClock, PoolConfig,
    PoolDelivery, PoolError, ProviderPool, SharedPool,
};
pub use resend::{DEFAULT_BASE_URL as RESEND_DEFAULT_BASE_URL, ResendProvider, is_message_problem};
pub use smtp::{SmtpProvider, SmtpTls};
pub(crate) use whatsapp::whatsapp_number;
pub use whatsapp::{
    DEFAULT_API_VERSION as WHATSAPP_DEFAULT_API_VERSION, WhatsAppProvider, template_payload,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::entity::{Channel, message};
use crate::templates::{Rendered, resolve_locale};

/// A message handed to a provider by the worker.
#[derive(Debug, Clone, PartialEq)]
pub struct OutgoingMessage {
    /// The message id: pass it on as an idempotency key where the provider takes one.
    pub id: Uuid,
    /// The organization.
    pub organization_id: Uuid,
    /// The unit.
    pub unit_id: Uuid,
    /// Providers that support idempotency (e.g. an `Idempotency-Key` header)
    /// should pass this on, so a retry after a lost response is not delivered twice.
    pub idempotency_key: String,
    /// The notification type (for WhatsApp: the Meta template name).
    pub kind: String,
    /// The channel.
    pub channel: Channel,
    /// The address, as the caller gave it.
    pub recipient: String,
    /// The locale the caller asked for, e.g. `id-ID`.
    pub locale: String,
    /// The template locale used, `id` or `en`.
    pub template_locale: &'static str,
    /// The template variables (decrypted).
    pub variables: Value,
    /// The message rendered from `templates/<kind>/<channel>.<template_locale>.jinja`.
    pub rendered: Rendered,
    /// When `send()` stored it.
    pub created_at: DateTime<Utc>,
    /// 1 on the first try, 2 on the first retry, ...
    pub attempt: u32,
}

impl OutgoingMessage {
    /// `variables`: the message's decrypted body.
    pub fn from_model(
        message: message::Model,
        variables: Value,
        rendered: Rendered,
        attempt: u32,
    ) -> Self {
        Self {
            template_locale: resolve_locale(&message.locale),
            rendered,
            id: message.id,
            organization_id: message.organization_id,
            unit_id: message.unit_id,
            idempotency_key: message.idempotency_key,
            kind: message.kind,
            channel: message.channel,
            recipient: message.recipient,
            locale: message.locale,
            variables,
            created_at: message.created_at,
            attempt,
        }
    }
}

/// Longest provider response kept in the delivery log, in characters.
pub const MAX_RESPONSE_CHARS: usize = 2000;

/// `text`, cut to [`MAX_RESPONSE_CHARS`].
pub fn clip(text: &str) -> String {
    let mut clipped: String = text.chars().take(MAX_RESPONSE_CHARS).collect();
    if clipped.len() < text.len() {
        clipped.push('…');
    }
    clipped
}

/// A provider accepted the message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delivered {
    /// The provider's id for the message, stored in
    /// `notify_deliveries.provider_message_id`.
    pub provider_message_id: Option<String>,
    /// What the provider answered (HTTP status and body, SMTP reply, ...),
    /// stored in `notify_deliveries.provider_response`.
    pub response: Option<String>,
}

/// A provider did not take the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    permanent: bool,
    message: String,
    response: Option<String>,
}

impl ProviderError {
    /// May work later (network, rate limit, disk full). Retried with backoff,
    /// and the pool tries the next provider.
    pub fn transient(message: impl Into<String>) -> Self {
        ProviderError {
            permanent: false,
            message: message.into(),
            response: None,
        }
    }

    /// Will never work (invalid recipient, rejected content). Not retried.
    pub fn permanent(message: impl Into<String>) -> Self {
        ProviderError {
            permanent: true,
            message: message.into(),
            response: None,
        }
    }

    /// Keeps what the provider answered, for the delivery log.
    pub fn with_response(mut self, response: impl Into<String>) -> Self {
        self.response = Some(clip(&response.into()));
        self
    }

    /// Whether the message itself cannot be delivered (not retried).
    pub fn is_permanent(&self) -> bool {
        self.permanent
    }

    /// What went wrong.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// What the provider answered, if kept.
    pub fn response(&self) -> Option<&str> {
        self.response.as_deref()
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = if self.permanent {
            "permanent"
        } else {
            "transient"
        };
        write!(f, "{kind}: {}", self.message)
    }
}

impl std::error::Error for ProviderError {}

/// A way to deliver messages. See the guide's Delivery chapter for writing one.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Stored in `notify_deliveries.provider`, e.g. `file`, `smtp`.
    fn name(&self) -> &str;

    /// Whether this provider delivers messages of `channel`.
    fn supports(&self, channel: Channel) -> bool;

    /// Delivers one message. Called outside any database transaction.
    ///
    /// After a crash or an expired lease, the same message can be handed over
    /// again. Providers should make repeated calls for one message id harmless.
    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError>;
}
