//! Who is calling the inbox API.
//!
//! Callers present a JSON Web Token signed with HS256 and the shared secret
//! `MILD_INBOX_JWT_SECRET`. The application that users log in to mints it
//! (any JWT library works) with these claims:
//!
//! ```json
//! { "sub": "<user id>", "org": "<organization id>", "unit": "<unit id>", "exp": 1795300000 }
//! ```
//!
//! The token goes in `Authorization: Bearer <token>`, or in
//! `?access_token=<token>` for the event stream, because a browser's
//! `EventSource` cannot set headers. Keep these tokens short-lived: query
//! strings can end up in proxy logs.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

use crate::provider::{ConfigError, Env};

/// Shortest accepted secret, in bytes (HS256 keys should be at least 256 bits).
pub const MIN_SECRET_LEN: usize = 32;
/// Clock difference tolerated for `exp` and `nbf`.
pub const LEEWAY_SECS: i64 = 30;

/// The caller: a user inside one organization and unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claims {
    /// `sub`: the user.
    pub user_id: Uuid,
    /// `org`: the organization.
    pub organization_id: Uuid,
    /// `unit`: the unit.
    pub unit_id: Uuid,
    /// `exp`: when the token stops working.
    pub expires_at: DateTime<Utc>,
}

/// Why a token was refused (the 401 answer says it).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// No token in the request.
    #[error("missing access token")]
    Missing,
    /// Not a JWT.
    #[error("malformed access token")]
    Malformed,
    /// Signed with something other than HS256.
    #[error("access token must be signed with HS256")]
    Algorithm,
    /// Not signed with this secret.
    #[error("invalid access token signature")]
    Signature,
    /// Past `exp` (with 30 seconds of leeway for clock differences).
    #[error("access token expired")]
    Expired,
    /// Before `nbf`.
    #[error("access token not valid yet")]
    NotYetValid,
    /// A claim is missing or not a UUID.
    #[error("access token claim {0:?} is missing or not a UUID")]
    Claim(&'static str),
}

/// The shared secret, from `MILD_INBOX_JWT_SECRET` only.
#[derive(Clone)]
pub struct InboxAuth {
    secret: Vec<u8>,
}

impl std::fmt::Debug for InboxAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InboxAuth { secret: *** }")
    }
}

impl InboxAuth {
    /// `MILD_INBOX_JWT_SECRET`, at least 32 bytes.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let secret = env.required("MILD_INBOX_JWT_SECRET")?;
        if secret.len() < MIN_SECRET_LEN {
            return Err(ConfigError::Invalid {
                var: "MILD_INBOX_JWT_SECRET",
                message: format!("must be at least {MIN_SECRET_LEN} bytes"),
            });
        }
        Ok(Self {
            secret: secret.into_bytes(),
        })
    }

    /// Checks the token and returns its claims.
    pub fn verify(&self, token: &str, now: DateTime<Utc>) -> Result<Claims, AuthError> {
        let token = token.trim();
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(AuthError::Malformed);
        };
        let (header_b64, payload_b64) = (header, payload);
        let decode = |p: &str| URL_SAFE_NO_PAD.decode(p).map_err(|_| AuthError::Malformed);
        let header: Value =
            serde_json::from_slice(&decode(header)?).map_err(|_| AuthError::Malformed)?;
        // Only HS256: rejects "none" and algorithm-confusion tokens.
        if header.get("alg").and_then(Value::as_str) != Some("HS256") {
            return Err(AuthError::Algorithm);
        }
        // The signature covers "<header>.<payload>" exactly as sent.
        let signing_input = &token[..header_b64.len() + 1 + payload_b64.len()];
        let signature = decode(signature)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("any key length");
        mac.update(signing_input.as_bytes());
        // Constant-time comparison (subtle::ConstantTimeEq).
        mac.verify_slice(&signature)
            .map_err(|_| AuthError::Signature)?;

        let claims: Value =
            serde_json::from_slice(&decode(payload)?).map_err(|_| AuthError::Malformed)?;
        let uuid = |name: &'static str| {
            claims
                .get(name)
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or(AuthError::Claim(name))
        };
        let exp = claims
            .get("exp")
            .and_then(Value::as_i64)
            .ok_or(AuthError::Claim("exp"))?;
        if now.timestamp() > exp + LEEWAY_SECS {
            return Err(AuthError::Expired);
        }
        if let Some(nbf) = claims.get("nbf").and_then(Value::as_i64)
            && now.timestamp() + LEEWAY_SECS < nbf
        {
            return Err(AuthError::NotYetValid);
        }
        Ok(Claims {
            user_id: uuid("sub")?,
            organization_id: uuid("org")?,
            unit_id: uuid("unit")?,
            expires_at: DateTime::from_timestamp(exp, 0).ok_or(AuthError::Claim("exp"))?,
        })
    }

    /// Mints a token, for tests, tools and Rust callers.
    pub fn issue(&self, claims: &Claims) -> String {
        let header = URL_SAFE_NO_PAD.encode(json!({ "alg": "HS256", "typ": "JWT" }).to_string());
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "sub": claims.user_id,
                "org": claims.organization_id,
                "unit": claims.unit_id,
                "exp": claims.expires_at.timestamp(),
            })
            .to_string(),
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("any key length");
        mac.update(format!("{header}.{payload}").as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{header}.{payload}.{signature}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> InboxAuth {
        InboxAuth {
            secret: b"0123456789abcdef0123456789abcdef".to_vec(),
        }
    }

    fn claims(exp_in: i64) -> Claims {
        Claims {
            user_id: Uuid::now_v7(),
            organization_id: Uuid::now_v7(),
            unit_id: Uuid::now_v7(),
            expires_at: DateTime::from_timestamp(Utc::now().timestamp() + exp_in, 0).unwrap(),
        }
    }

    #[test]
    fn round_trip() {
        let c = claims(600);
        assert_eq!(auth().verify(&auth().issue(&c), Utc::now()), Ok(c));
    }

    #[test]
    fn rejects_bad_tokens() {
        let a = auth();
        let now = Utc::now();
        let token = a.issue(&claims(600));
        assert_eq!(a.verify("", now), Err(AuthError::Malformed));
        assert_eq!(a.verify("a.b", now), Err(AuthError::Malformed));
        assert_eq!(
            a.verify(&format!("{token}.x"), now),
            Err(AuthError::Malformed)
        );

        // Signed with another secret.
        let other = InboxAuth {
            secret: b"another secret, also 32 bytes long".to_vec(),
        };
        assert_eq!(
            a.verify(&other.issue(&claims(600)), now),
            Err(AuthError::Signature)
        );

        // Payload swapped for another user's, signature kept.
        let mine: Vec<&str> = token.split('.').collect();
        let theirs = a.issue(&claims(600));
        let theirs: Vec<&str> = theirs.split('.').collect();
        let forged = format!("{}.{}.{}", mine[0], theirs[1], mine[2]);
        assert_eq!(a.verify(&forged, now), Err(AuthError::Signature));

        // alg "none" with no signature.
        let none = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        assert_eq!(
            a.verify(&format!("{none}.{}.", mine[1]), now),
            Err(AuthError::Algorithm)
        );

        assert_eq!(
            a.verify(&a.issue(&claims(-LEEWAY_SECS - 5)), now),
            Err(AuthError::Expired)
        );
        // Within the leeway is still fine.
        assert!(a.verify(&a.issue(&claims(-5)), now).is_ok());
    }

    #[test]
    fn secret_comes_from_the_environment_and_must_be_long() {
        let env = |v: &str| Env::from_pairs([("MILD_INBOX_JWT_SECRET", v)]);
        assert!(InboxAuth::from_env(&env("short")).is_err());
        assert!(InboxAuth::from_env(&env("0123456789abcdef0123456789abcdef")).is_ok());
        assert_eq!(
            InboxAuth::from_env(&Env::from_pairs(Vec::<(String, String)>::new()))
                .unwrap_err()
                .to_string(),
            "environment variable MILD_INBOX_JWT_SECRET is not set"
        );
    }
}
