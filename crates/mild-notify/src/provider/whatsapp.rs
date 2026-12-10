//! WhatsApp template messages through Meta's Cloud API, with plain reqwest.
//!
//! Request, response, error and webhook shapes are documented, with recorded
//! examples, in `tests/fixtures/whatsapp/README.md` in the repository.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::env::{ConfigError, Env};
use super::{Delivered, OutgoingMessage, Provider, ProviderError};
use crate::entity::Channel;

pub const DEFAULT_GRAPH_URL: &str = "https://graph.facebook.com";
/// The Graph API version used unless `WHATSAPP_API_VERSION` says otherwise.
pub const DEFAULT_API_VERSION: &str = "v24.0";

/// The Cloud API request body for a template message. The notification type
/// is the template name, the template locale is the language, and each
/// variable is a named body parameter (the template must use named
/// parameters). The message id goes into `biz_opaque_callback_data` and comes
/// back in every status webhook.
pub fn template_payload(message: &OutgoingMessage) -> Result<Value, ProviderError> {
    let to = whatsapp_number(&message.recipient).ok_or_else(|| {
        ProviderError::permanent(format!(
            "invalid WhatsApp recipient {:?}: expected a phone number in international format",
            message.recipient
        ))
    })?;
    let parameters: Vec<Value> = message
        .variables
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            let text = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            json!({ "type": "text", "parameter_name": name, "text": text })
        })
        .collect();
    let mut template = json!({
        "name": message.kind,
        "language": { "code": message.template_locale },
    });
    if !parameters.is_empty() {
        template["components"] = json!([{ "type": "body", "parameters": parameters }]);
    }
    Ok(json!({
        "messaging_product": "whatsapp",
        "recipient_type": "individual",
        "to": to,
        "type": "template",
        "template": template,
        "biz_opaque_callback_data": message.id.to_string(),
    }))
}

/// `+1 (555) 123-4567` -> `15551234567`; `None` unless 8 to 15 digits remain.
pub(crate) fn whatsapp_number(recipient: &str) -> Option<String> {
    let trimmed = recipient.trim();
    let rest = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let mut digits = String::new();
    for c in rest.chars() {
        match c {
            '0'..='9' => digits.push(c),
            ' ' | '-' | '(' | ')' | '.' => {}
            _ => return None,
        }
    }
    (8..=15).contains(&digits.len()).then_some(digits)
}

/// Whether a Cloud API error code means the message itself cannot be sent
/// (permanent) rather than a problem with the account, token or service
/// (transient). See the table in `tests/fixtures/whatsapp/README.md` in the repository.
pub fn is_message_problem(code: i64) -> bool {
    matches!(
        code,
        100 | 131008
            | 131009
            | 131021
            | 131026
            | 131030
            | 131049
            | 131050
            | 131051
            | 130472
            | 132000
            | 132001
            | 132005
            | 132007
            | 132012
            | 132015
            | 132016
    )
}

/// Sends template messages with the WhatsApp Cloud API. Settings come from
/// the environment:
///
/// | variable | |
/// |---|---|
/// | `WHATSAPP_ACCESS_TOKEN` | required (system user token) |
/// | `WHATSAPP_PHONE_NUMBER_ID` | required, the sending number's id |
/// | `WHATSAPP_API_VERSION` | default `v24.0` |
/// | `WHATSAPP_GRAPH_URL` | default `https://graph.facebook.com` |
/// | `WHATSAPP_TIMEOUT_SECS` | default 15 |
///
/// The delivery's `provider_message_id` is the `wamid`, which status
/// webhooks (see [`crate::webhook`]) use to find the delivery.
pub struct WhatsAppProvider {
    client: reqwest::Client,
    access_token: String,
    endpoint: String,
}

impl std::fmt::Debug for WhatsAppProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhatsAppProvider")
            .field("access_token", &"***")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl WhatsAppProvider {
    /// Reads the variables above from `env`.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let access_token = env.required("WHATSAPP_ACCESS_TOKEN")?;
        let phone_number_id = env.required("WHATSAPP_PHONE_NUMBER_ID")?;
        if !phone_number_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(ConfigError::Invalid {
                var: "WHATSAPP_PHONE_NUMBER_ID",
                message: format!("{phone_number_id:?}: expected the numeric phone number id"),
            });
        }
        let version = env
            .get("WHATSAPP_API_VERSION")
            .unwrap_or_else(|| DEFAULT_API_VERSION.to_owned());
        let graph = env
            .get("WHATSAPP_GRAPH_URL")
            .unwrap_or_else(|| DEFAULT_GRAPH_URL.to_owned());
        reqwest::Url::parse(&graph).map_err(|e| ConfigError::Invalid {
            var: "WHATSAPP_GRAPH_URL",
            message: format!("{graph:?}: {e}"),
        })?;
        let timeout = env.seconds("WHATSAPP_TIMEOUT_SECS", Duration::from_secs(15))?;
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .timeout(timeout)
            .user_agent(concat!("mild-notify/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ConfigError::Invalid {
                var: "WHATSAPP_GRAPH_URL",
                message: format!("cannot build HTTP client: {e}"),
            })?;
        Ok(Self {
            client,
            access_token,
            endpoint: format!(
                "{}/{}/{}/messages",
                graph.trim_end_matches('/'),
                version.trim_matches('/'),
                phone_number_id
            ),
        })
    }
}

#[async_trait]
impl Provider for WhatsAppProvider {
    fn name(&self) -> &str {
        "whatsapp"
    }

    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::WhatsApp
    }

    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        let body = template_payload(message)?;
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| {
                let what = if e.is_timeout() {
                    "timed out"
                } else {
                    "request failed"
                };
                ProviderError::transient(format!("whatsapp {what}: {e}"))
            })?;

        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        // The response repeats the number (contacts.input, wa_id): mask it.
        let answer = crate::mask::scrub(
            &format!("{} {text}", status.as_u16()),
            Channel::WhatsApp,
            &message.recipient,
        );
        let json: Option<Value> = serde_json::from_str(&text).ok();

        if status.is_success() {
            let wamid = json
                .as_ref()
                .and_then(|j| j.pointer("/messages/0/id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if wamid.is_none() {
                // Accepted, so do not send again; status webhooks will not
                // find this delivery though.
                tracing::warn!(%status, body = %text, "whatsapp accepted the message without an id");
            }
            return Ok(Delivered {
                provider_message_id: wamid,
                response: Some(super::clip(&answer)),
            });
        }

        let error = json.as_ref().and_then(|j| j.get("error"));
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_i64);
        let detail = match (code, error) {
            (Some(code), Some(e)) => {
                let field = |k: &str| e.pointer(k).and_then(Value::as_str);
                let mut d = format!(
                    "whatsapp {} ({code}): {}",
                    status.as_u16(),
                    field("/message").unwrap_or("no message")
                );
                if let Some(details) = field("/error_data/details") {
                    d.push_str(&format!(" - {details}"));
                }
                if let Some(trace) = field("/fbtrace_id") {
                    d.push_str(&format!(" [fbtrace_id {trace}]"));
                }
                d
            }
            _ => format!(
                "whatsapp {}: {}",
                status.as_u16(),
                text.chars().take(200).collect::<String>()
            ),
        };
        let error = if code.is_some_and(is_message_problem) {
            ProviderError::permanent(detail)
        } else {
            ProviderError::transient(detail)
        };
        Err(error.with_response(answer))
    }
}

#[cfg(test)]
mod tests {
    use super::whatsapp_number;

    #[test]
    fn whatsapp_numbers() {
        assert_eq!(
            whatsapp_number("+1 (555) 123-4567").as_deref(),
            Some("15551234567")
        );
        assert_eq!(
            whatsapp_number("6281234567890").as_deref(),
            Some("6281234567890")
        );
        assert_eq!(whatsapp_number("1234567"), None);
        assert_eq!(whatsapp_number("ada@example.com"), None);
        assert_eq!(whatsapp_number("+1 555 0100 ext 2"), None);
    }
}
