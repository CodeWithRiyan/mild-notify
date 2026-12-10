//! The RFC 5322 email built from a rendered message, shared by the file and
//! SMTP providers.

use lettre::Message;
use lettre::message::Mailbox;
use lettre::message::header::{ContentType, HeaderName, HeaderValue};

use super::{OutgoingMessage, ProviderError};

/// The recipient as an address; an invalid one can never be delivered.
pub(crate) fn recipient(message: &OutgoingMessage) -> Result<Mailbox, ProviderError> {
    message.recipient.parse().map_err(|e| {
        ProviderError::permanent(format!(
            "invalid email recipient {:?}: {e}",
            message.recipient
        ))
    })
}

pub(crate) fn subject(message: &OutgoingMessage) -> Result<&str, ProviderError> {
    message
        .rendered
        .subject
        .as_deref()
        .ok_or_else(|| ProviderError::permanent("email was rendered without a subject"))
}

/// `<message id>@mild-notify`, stable across retries and providers.
pub(crate) fn message_id(message: &OutgoingMessage) -> String {
    format!("<{}@mild-notify>", message.id)
}

pub(crate) fn build(from: &Mailbox, message: &OutgoingMessage) -> Result<Message, ProviderError> {
    let header = |name: &'static str, value: &str| {
        HeaderValue::new(HeaderName::new_from_ascii_str(name), value.to_owned())
    };
    Message::builder()
        .from(from.clone())
        .to(recipient(message)?)
        .subject(subject(message)?)
        .message_id(Some(message_id(message)))
        .raw_header(header("Content-Language", &message.locale))
        .raw_header(header("X-Mild-Message-Type", &message.kind))
        .raw_header(header("X-Mild-Idempotency-Key", &message.idempotency_key))
        .header(ContentType::TEXT_PLAIN)
        .body(message.rendered.body.clone())
        .map_err(|e| ProviderError::permanent(format!("cannot build email: {e}")))
}
