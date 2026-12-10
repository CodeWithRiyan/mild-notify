//! Email through Resend's HTTP API (`POST /emails`), with plain reqwest.
//!
//! The request and error shapes are documented, with recorded responses, in
//! `tests/fixtures/resend/README.md` in the repository.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;
use serde_json::{Value, json};

use super::env::{ConfigError, Env};
use super::{Delivered, OutgoingMessage, Provider, ProviderError, email};
use crate::entity::Channel;

/// Resend's API.
pub const DEFAULT_BASE_URL: &str = "https://api.resend.com";

/// Sends email with Resend. Settings come from the environment:
///
/// | variable | |
/// |---|---|
/// | `RESEND_API_KEY` | required (`re_...`) |
/// | `RESEND_FROM` | required, e.g. `Acme <noreply@acme.test>` (a verified domain) |
/// | `RESEND_BASE_URL` | default `https://api.resend.com` (the SDKs use the same variable) |
/// | `RESEND_TIMEOUT_SECS` | default 15 |
///
/// Every request carries `Idempotency-Key: <message id>`. If a response is
/// lost and the outbox retries within Resend's 24-hour key window, Resend
/// returns the first result instead of sending the email again.
pub struct ResendProvider {
    client: reqwest::Client,
    api_key: String,
    /// `RESEND_FROM` as written (checked to parse as an address).
    from: String,
    endpoint: String,
}

impl std::fmt::Debug for ResendProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("ResendProvider")
            .field("api_key", &"re_***")
            .field("from", &self.from)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl ResendProvider {
    /// Reads the variables above from `env`.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let api_key = env.required("RESEND_API_KEY")?;
        // Validate, but send it exactly as configured.
        env.mailbox("RESEND_FROM")?;
        let from = env.required("RESEND_FROM")?;
        let base = env
            .get("RESEND_BASE_URL")
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let parsed = reqwest::Url::parse(&base).map_err(|e| ConfigError::Invalid {
            var: "RESEND_BASE_URL",
            message: format!("{base:?}: {e}"),
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ConfigError::Invalid {
                var: "RESEND_BASE_URL",
                message: format!("{base:?}: expected an http(s) URL"),
            });
        }
        let timeout = env.seconds("RESEND_TIMEOUT_SECS", Duration::from_secs(15))?;
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .timeout(timeout)
            .user_agent(concat!("mild-notify/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ConfigError::Invalid {
                var: "RESEND_BASE_URL",
                message: format!("cannot build HTTP client: {e}"),
            })?;
        Ok(Self {
            client,
            api_key,
            from,
            endpoint: format!("{}/emails", base.trim_end_matches('/')),
        })
    }

    /// The JSON body of `POST /emails`.
    pub fn request_body(&self, message: &OutgoingMessage) -> Result<Value, ProviderError> {
        let to = email::recipient(message)?;
        let id = message.id.to_string();
        Ok(json!({
            "from": self.from,
            "to": [to.to_string()],
            "subject": email::subject(message)?,
            "text": message.rendered.body,
            "headers": {
                "Content-Language": message.locale,
                "X-Mild-Message-Id": id,
                "X-Mild-Idempotency-Key": message.idempotency_key,
            },
            // Tags come back in Resend's webhooks (delivered, bounced, ...).
            "tags": [
                { "name": "message_id", "value": id },
                { "name": "message_type", "value": tag_value(&message.kind) },
            ],
        }))
    }
}

/// Resend tags allow ASCII letters, digits, `_` and `-`, up to 256 characters.
fn tag_value(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(256)
        .collect()
}

/// Whether a Resend error means the message itself cannot be delivered
/// (permanent) rather than a problem with the provider (transient).
/// See the table in `tests/fixtures/resend/README.md` in the repository.
pub fn is_message_problem(status: StatusCode, name: &str) -> bool {
    match status.as_u16() {
        422 => matches!(
            name,
            "validation_error" | "invalid_parameter" | "invalid_attachment"
        ),
        409 => name == "invalid_idempotent_request",
        451 => true,
        _ => false,
    }
}

#[async_trait]
impl Provider for ResendProvider {
    fn name(&self) -> &str {
        "resend"
    }

    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::Email
    }

    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        let body = self.request_body(message)?;
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .header("Idempotency-Key", message.id.to_string())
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
                ProviderError::transient(format!("resend {what}: {e}"))
            })?;

        let status = response.status();
        let headers = response.headers().clone();
        let text = response.text().await.unwrap_or_default();
        let json: Option<Value> = serde_json::from_str(&text).ok();

        if status.is_success() {
            let id = json
                .as_ref()
                .and_then(|j| j.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if id.is_none() {
                // Accepted, so do not send again; just note the odd reply.
                tracing::warn!(%status, body = %text, "resend accepted the email without an id");
            }
            return Ok(Delivered {
                provider_message_id: id,
                response: Some(super::clip(&format!("{} {text}", status.as_u16()))),
            });
        }

        let field = |k: &str| json.as_ref().and_then(|j| j.get(k)).and_then(Value::as_str);
        let name = field("name").unwrap_or("unknown");
        let mut detail = match field("message") {
            Some(msg) => format!("resend {} {name}: {msg}", status.as_u16()),
            None => format!(
                "resend {}: {}",
                status.as_u16(),
                text.chars().take(200).collect::<String>()
            ),
        };
        if status == StatusCode::TOO_MANY_REQUESTS {
            let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("?");
            detail.push_str(&format!(
                " (ratelimit-limit {}, ratelimit-remaining {}, ratelimit-reset {}s)",
                h("ratelimit-limit"),
                h("ratelimit-remaining"),
                h("ratelimit-reset")
            ));
        }
        let error = if is_message_problem(status, name) {
            ProviderError::permanent(detail)
        } else {
            ProviderError::transient(detail)
        };
        Err(error.with_response(format!("{} {text}", status.as_u16())))
    }
}

#[cfg(test)]
mod tests {
    use super::tag_value;

    #[test]
    fn tag_values_are_sanitized() {
        assert_eq!(tag_value("order_shipped"), "order_shipped");
        assert_eq!(tag_value("a.b c/ü"), "a_b_c__");
    }
}
