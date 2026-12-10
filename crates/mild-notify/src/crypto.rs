//! Message bodies at rest: AES-256-GCM with a key from the environment.
//!
//! - `MILD_ENCRYPTION_KEY`: the current key, 32 random bytes in base64
//!   (`openssl rand -base64 32`). Required by the server.
//! - `MILD_ENCRYPTION_OLD_KEYS`: earlier keys, comma-separated, still
//!   accepted for reading after a key change. New bodies use the current key.
//!
//! A sealed body is `version (1) | key id (4) | nonce (12) | ciphertext+tag`.
//! The key id (first 4 bytes of SHA-256 of the key) tells which key opened
//! it. The nonce is random per body. The message id is authenticated with it
//! (AEAD associated data), so a body copied onto another message does not
//! decrypt.

use aes_gcm::aead::{Aead, Generate, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::entity::{Channel, message};
use crate::provider::{ConfigError, Env};

const VERSION: u8 = 1;
const KEY_ID_LEN: usize = 4;
const NONCE_LEN: usize = 12;
const HEADER_LEN: usize = 1 + KEY_ID_LEN + NONCE_LEN;

/// Why a sealed body did not open.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// Not something [`BodyCipher::seal`] wrote.
    #[error("sealed body is malformed")]
    Malformed,
    /// Sealed with a key that is neither the current nor an old key; the id is the key's.
    #[error("sealed body uses an unknown key (id {0}); add it to MILD_ENCRYPTION_OLD_KEYS")]
    UnknownKey(String),
    /// The key matches but decryption failed: wrong message id, or the data was changed.
    #[error("sealed body does not decrypt (wrong key, wrong message, or tampered)")]
    Decrypt,
    /// Opened, but not JSON ([`BodyCipher::open_json`]).
    #[error("decrypted body is not JSON")]
    NotJson,
}

struct SealingKey {
    id: [u8; KEY_ID_LEN],
    cipher: Aes256Gcm,
    /// Keys the recipient hash; derived, so the encryption key itself is
    /// never used for two purposes.
    lookup: Vec<u8>,
}

impl SealingKey {
    fn new(bytes: &[u8; 32]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut id = [0u8; KEY_ID_LEN];
        id.copy_from_slice(&digest[..KEY_ID_LEN]);
        let mut derive = <Hmac<Sha256> as KeyInit>::new_from_slice(bytes).expect("any key length");
        derive.update(b"mild-notify recipient lookup v1");
        SealingKey {
            id,
            cipher: Aes256Gcm::new_from_slice(bytes).expect("AES-256 takes a 32-byte key"),
            lookup: derive.finalize().into_bytes().to_vec(),
        }
    }

    fn recipient_hash(&self, channel: Channel, address: &str) -> String {
        let normalized = crate::suppression::normalize(channel, address)
            .unwrap_or_else(|| address.trim().to_lowercase());
        let mut mac =
            <Hmac<Sha256> as KeyInit>::new_from_slice(&self.lookup).expect("any key length");
        mac.update(format!("{channel}:{normalized}").as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }
}

/// Seals and opens message bodies.
pub struct BodyCipher {
    current: SealingKey,
    old: Vec<SealingKey>,
}

impl std::fmt::Debug for BodyCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BodyCipher")
            .field("key_id", &hex::encode(self.current.id))
            .field("old_keys", &self.old.len())
            .finish()
    }
}

fn parse_key(var: &'static str, b64: &str) -> Result<[u8; 32], ConfigError> {
    BASE64
        .decode(b64.trim())
        .ok()
        .and_then(|k| <[u8; 32]>::try_from(k.as_slice()).ok())
        .ok_or(ConfigError::Invalid {
            var,
            message: "expected 32 bytes in base64 (openssl rand -base64 32)".into(),
        })
}

impl BodyCipher {
    /// `MILD_ENCRYPTION_KEY` (required) and `MILD_ENCRYPTION_OLD_KEYS` (optional, comma-separated), each 32 bytes in base64.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let current = parse_key("MILD_ENCRYPTION_KEY", &env.required("MILD_ENCRYPTION_KEY")?)?;
        let old = env
            .get("MILD_ENCRYPTION_OLD_KEYS")
            .map(|list| {
                list.split(',')
                    .filter(|k| !k.trim().is_empty())
                    .map(|k| parse_key("MILD_ENCRYPTION_OLD_KEYS", k))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self::new(&current, &old))
    }

    /// A cipher with `current` for sealing and opening, and `old` keys for opening only.
    pub fn new(current: &[u8; 32], old: &[[u8; 32]]) -> Self {
        BodyCipher {
            current: SealingKey::new(current),
            old: old.iter().map(SealingKey::new).collect(),
        }
    }

    /// The current key's id, hex.
    pub fn key_id(&self) -> String {
        hex::encode(self.current.id)
    }

    /// Encrypts `plaintext` for the message `message_id` with the current key.
    pub fn seal(&self, message_id: Uuid, plaintext: &[u8]) -> Vec<u8> {
        let nonce = Nonce::generate();
        let ciphertext = self
            .current
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad: message_id.as_bytes(),
                },
            )
            .expect("AES-GCM encryption does not fail for in-memory buffers");
        let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
        out.push(VERSION);
        out.extend_from_slice(&self.current.id);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        out
    }

    /// Decrypts what [`seal`](Self::seal) wrote for `message_id`, with whichever key sealed it.
    pub fn open(&self, message_id: Uuid, sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if sealed.len() < HEADER_LEN || sealed[0] != VERSION {
            return Err(CryptoError::Malformed);
        }
        let id = &sealed[1..1 + KEY_ID_LEN];
        let key = std::iter::once(&self.current)
            .chain(&self.old)
            .find(|k| k.id == id)
            .ok_or_else(|| CryptoError::UnknownKey(hex::encode(id)))?;
        let nonce = Nonce::try_from(&sealed[1 + KEY_ID_LEN..HEADER_LEN])
            .map_err(|_| CryptoError::Malformed)?;
        key.cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &sealed[HEADER_LEN..],
                    aad: message_id.as_bytes(),
                },
            )
            .map_err(|_| CryptoError::Decrypt)
    }

    /// The keyed hash stored in `notify_messages.recipient_hash`: equal for
    /// the same address however it is written (see `suppression::normalize`).
    pub fn recipient_hash(&self, channel: Channel, address: &str) -> String {
        self.current.recipient_hash(channel, address)
    }

    /// The hashes `address` may be stored under: the current key's and the
    /// old keys' (for searching messages written before a key change).
    pub fn recipient_hashes(&self, channel: Channel, address: &str) -> Vec<String> {
        let mut hashes: Vec<String> = std::iter::once(&self.current)
            .chain(&self.old)
            .map(|k| k.recipient_hash(channel, address))
            .collect();
        hashes.dedup();
        hashes
    }

    /// [`seal`](Self::seal) for a JSON value.
    pub fn seal_json(&self, message_id: Uuid, value: &Value) -> Vec<u8> {
        self.seal(message_id, value.to_string().as_bytes())
    }

    /// [`open`](Self::open) for a JSON value.
    pub fn open_json(&self, message_id: Uuid, sealed: &[u8]) -> Result<Value, CryptoError> {
        serde_json::from_slice(&self.open(message_id, sealed)?).map_err(|_| CryptoError::NotJson)
    }
}

/// A message's variables: decrypted, or the plaintext of a row written before
/// encryption. `Ok(None)`: deleted by retention.
pub fn body(cipher: &BodyCipher, m: &message::Model) -> Result<Option<Value>, CryptoError> {
    match (&m.body, &m.variables) {
        (Some(sealed), _) => cipher.open_json(m.id, sealed).map(Some),
        (None, Some(plain)) => Ok(Some(plain.clone())),
        (None, None) => Ok(None),
    }
}

/// Encrypts plaintext bodies left from before encryption, in batches;
/// returns how many. Safe to run on several instances at once.
pub async fn encrypt_plaintext_bodies(
    db: &impl ConnectionTrait,
    cipher: &BodyCipher,
) -> Result<u64, DbErr> {
    let mut done = 0;
    loop {
        let rows: Vec<(Uuid, Option<Value>)> = message::Entity::find()
            .select_only()
            .column(message::Column::Id)
            .column(message::Column::Variables)
            .filter(message::Column::Variables.is_not_null())
            .filter(message::Column::Body.is_null())
            .limit(500)
            .into_tuple()
            .all(db)
            .await?;
        if rows.is_empty() {
            return Ok(done);
        }
        for (id, variables) in rows {
            let Some(variables) = variables else { continue };
            message::Entity::update_many()
                .col_expr(
                    message::Column::Body,
                    Expr::value(cipher.seal_json(id, &variables)),
                )
                .col_expr(
                    message::Column::Variables,
                    Expr::value(Option::<Value>::None),
                )
                .filter(message::Column::Id.eq(id))
                .filter(message::Column::Body.is_null())
                .exec(db)
                .await?;
            done += 1;
        }
    }
}

/// Fills `recipient_hash` on messages written before it existed; returns
/// how many. Safe to run on several instances at once.
pub async fn backfill_recipient_hashes(
    db: &impl ConnectionTrait,
    cipher: &BodyCipher,
) -> Result<u64, DbErr> {
    let mut done = 0;
    loop {
        let rows: Vec<(Uuid, Channel, String)> = message::Entity::find()
            .select_only()
            .column(message::Column::Id)
            .column(message::Column::Channel)
            .column(message::Column::Recipient)
            .filter(message::Column::RecipientHash.is_null())
            .limit(500)
            .into_tuple()
            .all(db)
            .await?;
        if rows.is_empty() {
            return Ok(done);
        }
        for (id, channel, recipient) in rows {
            message::Entity::update_many()
                .col_expr(
                    message::Column::RecipientHash,
                    Expr::value(cipher.recipient_hash(channel, &recipient)),
                )
                .filter(message::Column::Id.eq(id))
                .exec(db)
                .await?;
            done += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(n: u8) -> [u8; 32] {
        [n; 32]
    }

    #[test]
    fn seals_and_opens() {
        let c = BodyCipher::new(&key(1), &[]);
        let id = Uuid::now_v7();
        let body = json!({ "name": "Ada", "order_number": "INV-1" });
        let sealed = c.seal_json(id, &body);
        assert!(!sealed.windows(3).any(|w| w == b"Ada"), "plaintext visible");
        assert_eq!(c.open_json(id, &sealed), Ok(body.clone()));
        // Same body twice: different ciphertexts (random nonce).
        assert_ne!(c.seal_json(id, &body), sealed);
    }

    #[test]
    fn a_body_only_opens_for_its_message_and_untampered() {
        let c = BodyCipher::new(&key(1), &[]);
        let id = Uuid::now_v7();
        let sealed = c.seal(id, b"secret");
        assert_eq!(c.open(Uuid::now_v7(), &sealed), Err(CryptoError::Decrypt));
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert_eq!(c.open(id, &tampered), Err(CryptoError::Decrypt));
        assert_eq!(c.open(id, &sealed[..10]), Err(CryptoError::Malformed));
    }

    #[test]
    fn old_keys_still_open_after_a_key_change() {
        let id = Uuid::now_v7();
        let before = BodyCipher::new(&key(1), &[]).seal(id, b"kept");
        let after = BodyCipher::new(&key(2), &[key(1)]);
        assert_eq!(after.open(id, &before).unwrap(), b"kept");
        let forgot = BodyCipher::new(&key(2), &[]);
        assert!(matches!(
            forgot.open(id, &before),
            Err(CryptoError::UnknownKey(_))
        ));
    }

    #[test]
    fn recipient_hashes_match_however_the_address_is_written() {
        let c = BodyCipher::new(&key(1), &[]);
        let h = c.recipient_hash(Channel::WhatsApp, "+62 812-3456-7890");
        assert_eq!(h, c.recipient_hash(Channel::WhatsApp, "6281234567890"));
        assert_ne!(h, c.recipient_hash(Channel::Email, "6281234567890"));
        assert_eq!(
            c.recipient_hash(Channel::Email, "Ada <ADA@example.com>"),
            c.recipient_hash(Channel::Email, "ada@example.com")
        );
        // Another key, another hash: not guessable without the key.
        assert_ne!(
            h,
            BodyCipher::new(&key(2), &[]).recipient_hash(Channel::WhatsApp, "6281234567890")
        );
        // After a key change, searches also try the old key's hash.
        let rotated = BodyCipher::new(&key(2), &[key(1)]);
        assert!(
            rotated
                .recipient_hashes(Channel::WhatsApp, "6281234567890")
                .contains(&h)
        );
    }

    #[test]
    fn key_comes_from_the_environment() {
        let good = BASE64.encode(key(7));
        assert!(
            BodyCipher::from_env(&Env::from_pairs([("MILD_ENCRYPTION_KEY", good.as_str())]))
                .is_ok()
        );
        let short = BASE64.encode([1u8; 16]);
        assert!(
            BodyCipher::from_env(&Env::from_pairs([("MILD_ENCRYPTION_KEY", short.as_str())]))
                .is_err()
        );
        assert_eq!(
            BodyCipher::from_env(&Env::from_pairs(Vec::<(String, String)>::new()))
                .unwrap_err()
                .to_string(),
            "environment variable MILD_ENCRYPTION_KEY is not set"
        );
        let c = BodyCipher::from_env(&Env::from_pairs([
            ("MILD_ENCRYPTION_KEY", good.as_str()),
            (
                "MILD_ENCRYPTION_OLD_KEYS",
                &format!("{}, {}", BASE64.encode(key(1)), BASE64.encode(key(2))),
            ),
        ]))
        .unwrap();
        assert!(!format!("{c:?}").contains(&good));
    }
}
