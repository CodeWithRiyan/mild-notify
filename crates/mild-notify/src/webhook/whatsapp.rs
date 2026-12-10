//! WhatsApp Cloud API status webhooks: `sent`, `delivered`, `read`, `failed`.
//!
//! - `GET  /webhooks/whatsapp`: Meta's verification handshake.
//! - `POST /webhooks/whatsapp`: status reports. The `X-Hub-Signature-256` HMAC
//!   is checked in constant time before anything else is done with the body.
//!
//! Each status moves its delivery (found by `provider = 'whatsapp'` and
//! `provider_message_id = <wamid>`) forward, never backwards: see
//! [`DeliveryStatus::rank`]. The update is a single conditional `UPDATE`,
//! so concurrent or repeated webhooks cannot move a delivery back either.
//!
//! A `failed` report also marks the message `failed`, in the same
//! transaction, so mild-notify's view matches WhatsApp's: accepted by the API
//! (`sent`) but never delivered.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::DateTime;
use hmac::{Hmac, KeyInit, Mac};
use sea_orm::DatabaseConnection;
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::status::{StatusReport, apply_status_reports};
use crate::entity::DeliveryStatus;
use crate::provider::{ConfigError, Env};

/// The route.
pub const PATH: &str = "/webhooks/whatsapp";
/// The header with Meta's signature.
pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";
const PROVIDER: &str = "whatsapp";

/// Webhook secrets, read only from the environment:
/// `WHATSAPP_APP_SECRET` (the Meta app's secret, which signs every POST) and
/// `WHATSAPP_WEBHOOK_VERIFY_TOKEN` (the token entered when configuring the
/// webhook in Meta's dashboard).
#[derive(Clone)]
pub struct WebhookConfig {
    app_secret: String,
    verify_token: String,
}

impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebhookConfig { app_secret: ***, verify_token: *** }")
    }
}

impl WebhookConfig {
    /// Reads the two variables above.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        Ok(Self {
            app_secret: env.required("WHATSAPP_APP_SECRET")?,
            verify_token: env.required("WHATSAPP_WEBHOOK_VERIFY_TOKEN")?,
        })
    }
}

#[derive(Clone)]
struct AppState {
    db: DatabaseConnection,
    config: Arc<WebhookConfig>,
}

/// The webhook routes, ready to merge into the service's router.
pub fn router(db: DatabaseConnection, config: WebhookConfig) -> Router {
    Router::new()
        .route(PATH, get(verify).post(receive))
        .with_state(AppState {
            db,
            config: Arc::new(config),
        })
}

// ---- signature ----------------------------------------------------------------

/// Why a webhook's signature was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    /// No `X-Hub-Signature-256` header.
    #[error("missing X-Hub-Signature-256 header")]
    Missing,
    /// Not `sha256=<hex>`.
    #[error("X-Hub-Signature-256 is not sha256=<64 hex digits>")]
    Malformed,
    /// Not signed with the app secret.
    #[error("X-Hub-Signature-256 does not match the body")]
    Mismatch,
}

/// Checks `X-Hub-Signature-256: sha256=<hex>` against HMAC-SHA256(app secret,
/// raw body). The comparison is constant time (`Mac::verify_slice` compares
/// with `subtle::ConstantTimeEq`), and the expected value is never logged or
/// returned.
pub fn verify_signature(
    app_secret: &[u8],
    header: Option<&str>,
    body: &[u8],
) -> Result<(), SignatureError> {
    let header = header.ok_or(SignatureError::Missing)?;
    let hex_digest = header
        .trim()
        .strip_prefix("sha256=")
        .ok_or(SignatureError::Malformed)?;
    let signature = hex::decode(hex_digest).map_err(|_| SignatureError::Malformed)?;
    if signature.len() != 32 {
        // Only the length leaks, which is public anyway.
        return Err(SignatureError::Malformed);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(app_secret).expect("HMAC accepts any key length");
    mac.update(body);
    mac.verify_slice(&signature)
        .map_err(|_| SignatureError::Mismatch)
}

// ---- handlers -------------------------------------------------------------------

async fn verify(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let mode = params.get("hub.mode").map(String::as_str);
    let token = params
        .get("hub.verify_token")
        .map(String::as_str)
        .unwrap_or("");
    let challenge = params.get("hub.challenge");
    let token_ok: bool = token
        .as_bytes()
        .ct_eq(state.config.verify_token.as_bytes())
        .into();
    match (mode, challenge) {
        (Some("subscribe"), Some(challenge)) if token_ok => {
            (StatusCode::OK, challenge.clone()).into_response()
        }
        _ => {
            tracing::warn!("rejected WhatsApp webhook verification request");
            StatusCode::FORBIDDEN.into_response()
        }
    }
}

async fn receive(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let header = headers.get(SIGNATURE_HEADER).and_then(|v| v.to_str().ok());
    if let Err(e) = verify_signature(state.config.app_secret.as_bytes(), header, &body) {
        tracing::warn!(error = %e, "rejected WhatsApp webhook");
        return (StatusCode::UNAUTHORIZED, e.to_string()).into_response();
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")).into_response(),
    };
    let reports = parse_status_reports(&payload);
    match apply_status_reports(&state.db, &reports.statuses).await {
        Ok(mut outcome) => {
            outcome.ignored += reports.ignored;
            tracing::debug!(?outcome, "WhatsApp status webhook applied");
            if outcome.not_yet_recorded > 0 {
                // The worker has not committed these deliveries yet. Meta
                // retries non-2xx webhooks; applying again is harmless.
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "delivery not recorded yet, retry",
                )
                    .into_response()
            } else {
                StatusCode::OK.into_response()
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "could not apply WhatsApp status webhook");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ---- parsing ----------------------------------------------------------------------

/// What a webhook body reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedReports {
    /// The status reports.
    pub statuses: Vec<StatusReport>,
    /// Entries that are not status reports mild-notify tracks (other
    /// statuses such as `deleted`, malformed entries).
    pub ignored: usize,
}

/// Collects every status report in a webhook body
/// (`entry[].changes[].value.statuses[]`). Other webhooks (incoming messages,
/// account updates) yield nothing.
pub fn parse_status_reports(payload: &Value) -> ParsedReports {
    let mut out = ParsedReports::default();
    if payload.get("object").and_then(Value::as_str) != Some("whatsapp_business_account") {
        return out;
    }
    let statuses = payload
        .get("entry")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| e.get("changes").and_then(Value::as_array))
        .flatten()
        .filter(|c| c.get("field").and_then(Value::as_str) == Some("messages"))
        .filter_map(|c| c.pointer("/value/statuses").and_then(Value::as_array))
        .flatten();
    for s in statuses {
        match parse_one(s) {
            Some(report) => out.statuses.push(report),
            None => {
                tracing::debug!(status = %s, "ignored WhatsApp status");
                out.ignored += 1;
            }
        }
    }
    out
}

fn parse_one(s: &Value) -> Option<StatusReport> {
    let wamid = s.get("id")?.as_str()?.to_owned();
    let status = match s.get("status")?.as_str()? {
        "sent" => DeliveryStatus::Sent,
        "delivered" => DeliveryStatus::Delivered,
        "read" => DeliveryStatus::Read,
        "failed" => DeliveryStatus::Failed,
        _ => return None,
    };
    // Unix seconds, as a string in Meta's examples and a number elsewhere.
    let secs = match s.get("timestamp")? {
        Value::String(t) => t.parse::<i64>().ok()?,
        Value::Number(n) => n.as_i64()?,
        _ => return None,
    };
    let at = DateTime::from_timestamp(secs, 0)?;
    let error = (status == DeliveryStatus::Failed).then(|| match s.pointer("/errors/0") {
        Some(e) => {
            let text = |k: &str| e.pointer(k).and_then(Value::as_str);
            let mut t = format!(
                "whatsapp reported failure {}: {}",
                e.get("code").and_then(Value::as_i64).unwrap_or_default(),
                text("/title").or(text("/message")).unwrap_or("no title")
            );
            if let Some(d) = text("/error_data/details") {
                t.push_str(&format!(" - {d}"));
            }
            t
        }
        None => "whatsapp reported failure without details".to_owned(),
    });
    Some(StatusReport {
        provider: PROVIDER,
        provider_message_id: wamid,
        status,
        at,
        error,
        message_id: s
            .get("biz_opaque_callback_data")
            .and_then(Value::as_str)
            .and_then(|c| Uuid::parse_str(c).ok()),
    })
}

#[cfg(test)]
mod tests {
    /// Timing cannot be observed by a behavior test: a plain `==` passes
    /// every webhook test. This check fails if the signature comparison
    /// stops going through `Mac::verify_slice` (`subtle::ConstantTimeEq`).
    #[test]
    fn signature_comparison_stays_constant_time() {
        let src = include_str!("whatsapp.rs");
        let start = src.find("pub fn verify_signature(").unwrap();
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("mac.verify_slice(&signature)"), "{body}");
        assert!(
            !body.contains("=="),
            "compare signatures with verify_slice, not ==:\n{body}"
        );
        assert!(
            !body.contains("finalize"),
            "do not extract the expected MAC:\n{body}"
        );
    }
}
