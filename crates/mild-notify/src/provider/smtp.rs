//! Email over SMTP with lettre's async transport.

use std::time::Duration;

use async_trait::async_trait;
use lettre::message::Mailbox;
use lettre::transport::smtp::AsyncSmtpTransportBuilder;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

use super::env::{ConfigError, Env};
use super::{Delivered, OutgoingMessage, Provider, ProviderError, email};
use crate::entity::Channel;

/// How the SMTP connection is encrypted (`SMTP_TLS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpTls {
    /// Plain connection upgraded with STARTTLS (usually port 587).
    StartTls,
    /// TLS from the first byte (usually port 465).
    Tls,
    /// No encryption: only for local test servers.
    None,
}

/// Sends email through an SMTP server. Settings come from the environment:
///
/// | variable | |
/// |---|---|
/// | `SMTP_HOST` | required |
/// | `SMTP_FROM` | required, e.g. `Acme <noreply@acme.test>` |
/// | `SMTP_TLS` | `starttls` (default), `tls` or `none` |
/// | `SMTP_PORT` | default 587 / 465 / 25 by `SMTP_TLS` |
/// | `SMTP_USERNAME`, `SMTP_PASSWORD` | optional, both or neither |
/// | `SMTP_TIMEOUT_SECS` | default 15 |
///
/// SMTP replies 550-559 (mailbox unavailable, address rejected, message
/// refused) are permanent: the message cannot be delivered. Everything else
/// (4xx, authentication failures, connection errors, timeouts) is a provider
/// problem: the pool tries the next provider and the outbox retries later.
pub struct SmtpProvider {
    builder: AsyncSmtpTransportBuilder,
    /// Created on first use: lettre's connection pool starts a tokio task,
    /// so building it needs a running runtime, which `from_env` may not have.
    transport: std::sync::OnceLock<AsyncSmtpTransport<Tokio1Executor>>,
    from: Mailbox,
    host: String,
    port: u16,
}

impl std::fmt::Debug for SmtpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpProvider")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("from", &self.from.to_string())
            .finish_non_exhaustive()
    }
}

impl SmtpProvider {
    /// Reads the variables above from `env`. Does not connect yet.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let host = env.required("SMTP_HOST")?;
        let from = env.mailbox("SMTP_FROM")?;
        let tls = match env
            .get("SMTP_TLS")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("starttls") => SmtpTls::StartTls,
            Some("tls") => SmtpTls::Tls,
            Some("none") => SmtpTls::None,
            Some(other) => {
                return Err(ConfigError::Invalid {
                    var: "SMTP_TLS",
                    message: format!("{other:?}: expected starttls, tls or none"),
                });
            }
        };
        let port = env.parsed::<u16>("SMTP_PORT")?.unwrap_or(match tls {
            SmtpTls::StartTls => 587,
            SmtpTls::Tls => 465,
            SmtpTls::None => 25,
        });
        let timeout = env.seconds("SMTP_TIMEOUT_SECS", Duration::from_secs(15))?;
        let credentials = match (env.get("SMTP_USERNAME"), env.get("SMTP_PASSWORD")) {
            (Some(user), Some(password)) => Some(Credentials::new(user, password)),
            (None, None) => None,
            (Some(_), None) => return Err(ConfigError::Missing("SMTP_PASSWORD")),
            (None, Some(_)) => return Err(ConfigError::Missing("SMTP_USERNAME")),
        };

        let tls_params = || {
            TlsParameters::new(host.clone()).map_err(|e| ConfigError::Invalid {
                var: "SMTP_HOST",
                message: e.to_string(),
            })
        };
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host.clone())
            .port(port)
            .timeout(Some(timeout))
            .tls(match tls {
                SmtpTls::StartTls => Tls::Required(tls_params()?),
                SmtpTls::Tls => Tls::Wrapper(tls_params()?),
                SmtpTls::None => Tls::None,
            });
        if let Some(credentials) = credentials {
            builder = builder.credentials(credentials);
        }
        Ok(Self {
            builder,
            transport: std::sync::OnceLock::new(),
            from,
            host,
            port,
        })
    }
}

#[async_trait]
impl Provider for SmtpProvider {
    fn name(&self) -> &str {
        "smtp"
    }

    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::Email
    }

    async fn deliver(&self, message: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        let email = email::build(&self.from, message)?;
        let transport = self.transport.get_or_init(|| self.builder.clone().build());
        match transport.send(email).await {
            Ok(reply) => Ok(Delivered {
                provider_message_id: Some(email::message_id(message)),
                // e.g. "250 2.0.0 queued as 4Bq9x"
                response: Some(super::clip(&format!(
                    "{} {}",
                    reply.code(),
                    reply.message().collect::<Vec<_>>().join(" ")
                ))),
            }),
            Err(e) => {
                let code = e.status().map(|c| c.to_string());
                let text = format!("smtp {}:{}: {e}", self.host, self.port);
                let reply = e.to_string();
                let error = if code.as_deref().is_some_and(|c| c.starts_with("55")) {
                    ProviderError::permanent(text)
                } else {
                    ProviderError::transient(text)
                };
                Err(error.with_response(reply))
            }
        }
    }
}
