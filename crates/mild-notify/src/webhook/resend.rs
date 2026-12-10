//! Resend webhooks: delivery, bounce and complaint events.
//!
//! | route | events | secret |
//! |---|---|---|
//! | `POST /webhooks/resend/delivery` | `email.sent`, `email.delivered`, `email.delivery_delayed`, `email.failed` | `RESEND_WEBHOOK_SECRET_DELIVERY` |
//! | `POST /webhooks/resend/bounce` | `email.bounced`, `email.suppressed` | `RESEND_WEBHOOK_SECRET_BOUNCE` |
//! | `POST /webhooks/resend/complaint` | `email.complained` | `RESEND_WEBHOOK_SECRET_COMPLAINT` |
//!
//! `RESEND_WEBHOOK_SECRET` is the fallback for a route without its own
//! secret; a route with neither is not mounted. Every request's Svix
//! signature is checked (in constant time, with a 5-minute timestamp window)
//! before the body is parsed.
//!
//! A permanent bounce, a complaint, or Resend refusing an address on its own
//! suppression list (`email.suppressed`) puts the recipient on mild-notify's
//! suppression list, so later messages to it are skipped before any API
//! call and use no Resend quota. What each event does is documented with the recorded payloads in
//! `tests/fixtures/resend/README.md` in the repository.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sea_orm::DatabaseConnection;
use serde_json::Value;
use sha2::Sha256;
use uuid::Uuid;

use super::status::{StatusReport, apply_status_reports};
use crate::entity::{Channel, DeliveryStatus};
use crate::provider::{ConfigError, Env};
use crate::suppression;

/// Route for delivery events.
pub const DELIVERY_PATH: &str = "/webhooks/resend/delivery";
/// Route for bounce events.
pub const BOUNCE_PATH: &str = "/webhooks/resend/bounce";
/// Route for complaint events.
pub const COMPLAINT_PATH: &str = "/webhooks/resend/complaint";
/// Svix rejects signatures whose timestamp is further than this from now.
pub const TOLERANCE_SECS: i64 = 5 * 60;
const PROVIDER: &str = "resend";
const SOURCE: &str = "resend";

// ---- signature (Svix) -------------------------------------------------------------

/// A `whsec_...` signing secret (the base64 after the prefix is the HMAC key).
#[derive(Clone)]
pub struct SigningSecret(Vec<u8>);

impl std::fmt::Debug for SigningSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningSecret(***)")
    }
}

impl SigningSecret {
    /// Parses `whsec_...` (the prefix is optional); `None` if it is not base64.
    pub fn parse(secret: &str) -> Option<Self> {
        let b64 = secret.trim();
        let b64 = b64.strip_prefix("whsec_").unwrap_or(b64);
        BASE64
            .decode(b64)
            .ok()
            .filter(|k| !k.is_empty())
            .map(SigningSecret)
    }

    fn mac(&self, id: &str, timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("any key length");
        mac.update(format!("{id}.{timestamp}.").as_bytes());
        mac.update(body);
        mac
    }

    /// The `svix-signature` value for a body (for tests and tools).
    pub fn sign(&self, id: &str, timestamp: i64, body: &[u8]) -> String {
        let digest = self.mac(id, timestamp, body).finalize().into_bytes();
        format!("v1,{}", BASE64.encode(digest))
    }
}

/// Why a webhook's signature was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SvixError {
    /// A `svix-*` header is missing.
    #[error("missing {0} header")]
    Missing(&'static str),
    /// `svix-timestamp` is not a number.
    #[error("invalid svix-timestamp")]
    Timestamp,
    /// Signed more than [`TOLERANCE_SECS`] away from now.
    #[error("svix-timestamp is more than 5 minutes from now")]
    Stale,
    /// No signature matches.
    #[error("no valid v1 signature")]
    Signature,
}

/// Checks a Svix-signed request: `svix-id`, `svix-timestamp`, and
/// `svix-signature` (`v1,<base64>`, possibly several, space-separated).
/// Each candidate is compared in constant time (`Mac::verify_slice`).
pub fn verify(
    secret: &SigningSecret,
    headers: &HeaderMap,
    body: &[u8],
    now: DateTime<Utc>,
) -> Result<(), SvixError> {
    let header = |svix: &'static str, plain: &'static str| {
        headers
            .get(svix)
            .or_else(|| headers.get(plain))
            .and_then(|v| v.to_str().ok())
            .ok_or(SvixError::Missing(svix))
    };
    let id = header("svix-id", "webhook-id")?;
    let timestamp: i64 = header("svix-timestamp", "webhook-timestamp")?
        .trim()
        .parse()
        .map_err(|_| SvixError::Timestamp)?;
    if (now.timestamp() - timestamp).abs() > TOLERANCE_SECS {
        return Err(SvixError::Stale);
    }
    let signatures = header("svix-signature", "webhook-signature")?;
    let mac = secret.mac(id, timestamp, body);
    let valid = signatures
        .split(' ')
        .filter_map(|s| s.split_once(','))
        .filter(|(version, _)| *version == "v1")
        .filter_map(|(_, b64)| BASE64.decode(b64).ok())
        .any(|candidate| mac.clone().verify_slice(&candidate).is_ok());
    if valid {
        Ok(())
    } else {
        Err(SvixError::Signature)
    }
}

// ---- configuration and routes -------------------------------------------------------

/// Signing secrets per route, from the environment only.
#[derive(Debug, Clone, Default)]
pub struct WebhookConfig {
    /// Secret of the delivery endpoint.
    pub delivery: Option<SigningSecret>,
    /// Secret of the bounce endpoint.
    pub bounce: Option<SigningSecret>,
    /// Secret of the complaint endpoint.
    pub complaint: Option<SigningSecret>,
}

impl WebhookConfig {
    /// `RESEND_WEBHOOK_SECRET_DELIVERY`, `_BOUNCE`, `_COMPLAINT`, each falling back to `RESEND_WEBHOOK_SECRET`.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let secret = |var: &'static str| -> Result<Option<SigningSecret>, ConfigError> {
            env.get(var)
                .map(|v| {
                    SigningSecret::parse(&v).ok_or(ConfigError::Invalid {
                        var,
                        message: "expected a whsec_... signing secret".into(),
                    })
                })
                .transpose()
        };
        let fallback = secret("RESEND_WEBHOOK_SECRET")?;
        Ok(Self {
            delivery: secret("RESEND_WEBHOOK_SECRET_DELIVERY")?.or_else(|| fallback.clone()),
            bounce: secret("RESEND_WEBHOOK_SECRET_BOUNCE")?.or_else(|| fallback.clone()),
            complaint: secret("RESEND_WEBHOOK_SECRET_COMPLAINT")?.or(fallback),
        })
    }

    /// Whether no endpoint has a secret (then no route is served).
    pub fn is_empty(&self) -> bool {
        self.delivery.is_none() && self.bounce.is_none() && self.complaint.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Delivery,
    Bounce,
    Complaint,
}

impl Kind {
    fn accepts(self, event: &str) -> bool {
        match self {
            Kind::Delivery => matches!(
                event,
                "email.sent" | "email.delivered" | "email.delivery_delayed" | "email.failed"
            ),
            Kind::Bounce => matches!(event, "email.bounced" | "email.suppressed"),
            Kind::Complaint => event == "email.complained",
        }
    }
}

#[derive(Clone)]
struct RouteState {
    db: DatabaseConnection,
    secret: Arc<SigningSecret>,
    kind: Kind,
}

/// The routes that have a secret.
pub fn router(db: DatabaseConnection, config: WebhookConfig) -> Router {
    let mut router = Router::new();
    for (path, kind, secret) in [
        (DELIVERY_PATH, Kind::Delivery, config.delivery),
        (BOUNCE_PATH, Kind::Bounce, config.bounce),
        (COMPLAINT_PATH, Kind::Complaint, config.complaint),
    ] {
        if let Some(secret) = secret {
            router = router.merge(Router::new().route(path, post(receive)).with_state(
                RouteState {
                    db: db.clone(),
                    secret: Arc::new(secret),
                    kind,
                },
            ));
        }
    }
    router
}

async fn receive(State(st): State<RouteState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(e) = verify(&st.secret, &headers, &body, Utc::now()) {
        tracing::warn!(error = %e, route = ?st.kind, "rejected Resend webhook");
        return (StatusCode::UNAUTHORIZED, e.to_string()).into_response();
    }
    let event = match parse(&body) {
        Ok(e) => e,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    if !st.kind.accepts(&event.kind) {
        // Acknowledge, so Resend does not retry a subscription mistake forever.
        tracing::warn!(event = event.kind, route = ?st.kind, "Resend event sent to the wrong route, ignored");
        return StatusCode::OK.into_response();
    }
    match handle(&st.db, &event).await {
        Ok(Handled::Done) => StatusCode::OK.into_response(),
        Ok(Handled::NotYetRecorded) => {
            // Resend retries non-2xx deliveries; handling again is harmless.
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "delivery not recorded yet, retry",
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "could not handle Resend webhook");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ---- events ---------------------------------------------------------------------------

/// The parts of a Resend email event mild-notify uses.
#[derive(Debug, Clone, PartialEq)]
pub struct EmailEvent {
    /// `email.bounced`, ...
    pub kind: String,
    /// When Resend says it happened.
    pub at: DateTime<Utc>,
    /// The id `POST /emails` returned.
    pub email_id: String,
    /// The recipients.
    pub to: Vec<String>,
    /// Our message id, from the `message_id` tag.
    pub message_id: Option<Uuid>,
    /// `Permanent`, `Transient`, `Undetermined` (bounces only).
    pub bounce_type: Option<String>,
    /// Bounce subtype, e.g. `General`.
    pub bounce_sub_type: Option<String>,
    /// What the receiving server said.
    pub bounce_message: Option<String>,
    /// `email.suppressed`: Resend's list entry (`type`, `message`).
    pub suppressed_type: Option<String>,
    /// `email.suppressed`: why Resend suppressed the address.
    pub suppressed_message: Option<String>,
    /// `email.failed`: why Resend could not send it.
    pub failed_reason: Option<String>,
}

/// Reads a Resend webhook body.
pub fn parse(body: &[u8]) -> Result<EmailEvent, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let text = |p: &str| v.pointer(p).and_then(Value::as_str);
    let kind = text("/type").ok_or("missing type")?.to_owned();
    let at = text("/created_at")
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
        .ok_or("missing or invalid created_at")?;
    Ok(EmailEvent {
        kind,
        at,
        email_id: text("/data/email_id")
            .ok_or("missing data.email_id")?
            .to_owned(),
        to: v
            .pointer("/data/to")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        message_id: text("/data/tags/message_id").and_then(|t| Uuid::parse_str(t).ok()),
        bounce_type: text("/data/bounce/type").map(str::to_owned),
        bounce_sub_type: text("/data/bounce/subType").map(str::to_owned),
        bounce_message: text("/data/bounce/message").map(str::to_owned),
        suppressed_type: text("/data/suppressed/type").map(str::to_owned),
        suppressed_message: text("/data/suppressed/message").map(str::to_owned),
        failed_reason: text("/data/failed/reason").map(str::to_owned),
    })
}

enum Handled {
    Done,
    NotYetRecorded,
}

async fn handle(db: &DatabaseConnection, e: &EmailEvent) -> Result<Handled, sea_orm::DbErr> {
    let report = |status: DeliveryStatus, error: Option<String>| StatusReport {
        provider: PROVIDER,
        provider_message_id: e.email_id.clone(),
        status,
        at: e.at,
        error,
        message_id: e.message_id,
    };
    let reports = match e.kind.as_str() {
        "email.sent" => vec![report(DeliveryStatus::Sent, None)],
        "email.delivered" => vec![report(DeliveryStatus::Delivered, None)],
        "email.delivery_delayed" => {
            tracing::info!(
                email_id = e.email_id,
                "Resend reports the delivery is delayed"
            );
            vec![]
        }
        "email.bounced" => {
            let permanent = e.bounce_type.as_deref() == Some("Permanent");
            let detail = format!(
                "bounced ({}/{}): {}",
                e.bounce_type.as_deref().unwrap_or("?"),
                e.bounce_sub_type.as_deref().unwrap_or("?"),
                e.bounce_message.as_deref().unwrap_or("no message")
            );
            if permanent {
                suppress(db, e, suppression::HARD_BOUNCE, &detail).await?;
            }
            vec![report(
                DeliveryStatus::Failed,
                Some(format!("resend {detail}")),
            )]
        }
        "email.suppressed" => {
            // Resend accepted the call but sent nothing: the address is on
            // its suppression list. Mirror it, so we stop calling Resend.
            let kind = e.suppressed_type.as_deref().unwrap_or("?");
            let detail = format!(
                "Resend suppressed it ({kind}): {}",
                e.suppressed_message.as_deref().unwrap_or("no message")
            );
            let reason = if kind.to_ascii_lowercase().contains("complaint") {
                suppression::COMPLAINT
            } else {
                suppression::HARD_BOUNCE
            };
            suppress(db, e, reason, &detail).await?;
            vec![report(
                DeliveryStatus::Failed,
                Some(format!("resend {detail}")),
            )]
        }
        "email.failed" => {
            let reason = e.failed_reason.as_deref().unwrap_or("no reason given");
            vec![report(
                DeliveryStatus::Failed,
                Some(format!("resend could not send it: {reason}")),
            )]
        }
        "email.complained" => {
            let detail = format!("spam complaint on email {}", e.email_id);
            suppress(db, e, suppression::COMPLAINT, &detail).await?;
            vec![]
        }
        _ => vec![],
    };
    let outcome = apply_status_reports(db, &reports).await?;
    Ok(if outcome.not_yet_recorded > 0 {
        Handled::NotYetRecorded
    } else {
        Handled::Done
    })
}

/// Every recipient of the email goes on the list, whoever sent it.
async fn suppress(
    db: &DatabaseConnection,
    e: &EmailEvent,
    reason: &str,
    detail: &str,
) -> Result<(), sea_orm::DbErr> {
    for address in &e.to {
        if let Err(invalid) = suppression::add(
            db,
            Channel::Email,
            address,
            reason,
            SOURCE,
            Some(detail),
            e.at,
        )
        .await?
        {
            tracing::warn!(%invalid, "cannot suppress");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Timing cannot be observed by a behavior test; this fails if the
    /// comparison stops going through `Mac::verify_slice`.
    #[test]
    fn signature_comparison_stays_constant_time() {
        let src = include_str!("resend.rs");
        let start = src.find("pub fn verify(").unwrap();
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("verify_slice(&candidate)"), "{body}");
        // Extracting the expected MAC is the first step of a non-constant-time
        // comparison. (`==` on the public "v1" version tag is fine.)
        assert!(
            !body.contains("finalize"),
            "do not extract the expected MAC:\n{body}"
        );
    }
}
