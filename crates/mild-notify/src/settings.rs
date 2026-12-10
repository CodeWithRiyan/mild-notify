//! Where configuration comes from.
//!
//! | kind | where | examples |
//! |---|---|---|
//! | shared settings | `notify_settings` table ([`SETTINGS`]) | provider order, sender addresses, timeouts, retention |
//! | secrets | process environment only ([`SECRET_ENV`]) | API keys, webhook secrets, the encryption key |
//! | per instance | process environment ([`INSTANCE_ENV`]) | `DATABASE_URL`, listen address, worker count |
//!
//! Shared settings are changed with `mild-notify settings set <key> <value>`.
//! Every instance picks the change up at once (PostgreSQL `NOTIFY`) or within
//! 30 seconds, so no redeploy is needed. Inside the code, settings are read
//! through [`Env`] under their historical variable names, so providers do
//! not care where a value came from: see [`layered`].

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend, DbErr, EntityTrait,
    QueryFilter, Statement,
};

use crate::entity::setting;
use crate::provider::Env;

/// How a setting's value is checked before it is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Comma-separated provider names, in priority order.
    Providers(&'static [&'static str]),
    /// A whole number at least this big.
    Integer(i64),
    /// Seconds, may have a fraction.
    Seconds,
    /// An address like `Name <user@example.com>`.
    Mailbox,
    /// An http(s) URL.
    Url,
    /// One of these words.
    Choice(&'static [&'static str]),
    /// Digits only.
    Digits,
    /// Any text.
    Text,
}

/// A shared setting: see [`SETTINGS`].
#[derive(Debug, Clone, Copy)]
pub struct Setting {
    /// The key in `notify_settings`, e.g. `providers.email`.
    pub key: &'static str,
    /// The name the code reads it under (its former environment variable).
    pub var: &'static str,
    /// How its value is checked.
    pub kind: Kind,
    /// Used when the setting is not stored (for display; the reading code
    /// applies it).
    pub default: Option<&'static str>,
    /// What it does (shown by `mild-notify settings list`).
    pub description: &'static str,
}

const fn s(
    key: &'static str,
    var: &'static str,
    kind: Kind,
    default: Option<&'static str>,
    description: &'static str,
) -> Setting {
    Setting {
        key,
        var,
        kind,
        default,
        description,
    }
}

const EMAIL_PROVIDERS: &[&str] = &["resend", "smtp", "file"];
const WHATSAPP_PROVIDERS: &[&str] = &["whatsapp", "file"];

/// Every shared setting.
pub const SETTINGS: &[Setting] = &[
    s(
        "providers.email",
        "MILD_EMAIL_PROVIDERS",
        Kind::Providers(EMAIL_PROVIDERS),
        Some("file"),
        "email providers in priority order",
    ),
    s(
        "providers.whatsapp",
        "MILD_WHATSAPP_PROVIDERS",
        Kind::Providers(WHATSAPP_PROVIDERS),
        Some("file"),
        "WhatsApp providers in priority order",
    ),
    s(
        "providers.timeout_secs",
        "MILD_PROVIDER_TIMEOUT_SECS",
        Kind::Seconds,
        Some("20"),
        "longest a provider call may take",
    ),
    s(
        "breaker.failure_threshold",
        "MILD_BREAKER_FAILURE_THRESHOLD",
        Kind::Integer(1),
        Some("5"),
        "failures in a row that open a provider's circuit",
    ),
    s(
        "breaker.cooling_secs",
        "MILD_BREAKER_COOLING_SECS",
        Kind::Seconds,
        Some("30"),
        "how long an open circuit waits before a trial call",
    ),
    s(
        "file.outbox_dir",
        "MILD_FILE_OUTBOX_DIR",
        Kind::Text,
        Some("outbox"),
        "where the file provider writes",
    ),
    s(
        "resend.from",
        "RESEND_FROM",
        Kind::Mailbox,
        None,
        "sender, e.g. Acme <noreply@acme.example> (a verified domain)",
    ),
    s(
        "resend.base_url",
        "RESEND_BASE_URL",
        Kind::Url,
        Some("https://api.resend.com"),
        "Resend API base URL",
    ),
    s(
        "resend.timeout_secs",
        "RESEND_TIMEOUT_SECS",
        Kind::Seconds,
        Some("15"),
        "Resend request timeout",
    ),
    s("smtp.host", "SMTP_HOST", Kind::Text, None, "SMTP server"),
    s(
        "smtp.port",
        "SMTP_PORT",
        Kind::Integer(1),
        None,
        "SMTP port (default by smtp.tls: 587, 465, 25)",
    ),
    s(
        "smtp.tls",
        "SMTP_TLS",
        Kind::Choice(&["starttls", "tls", "none"]),
        Some("starttls"),
        "SMTP encryption",
    ),
    s("smtp.from", "SMTP_FROM", Kind::Mailbox, None, "SMTP sender"),
    s(
        "smtp.timeout_secs",
        "SMTP_TIMEOUT_SECS",
        Kind::Seconds,
        Some("15"),
        "SMTP timeout",
    ),
    s(
        "whatsapp.phone_number_id",
        "WHATSAPP_PHONE_NUMBER_ID",
        Kind::Digits,
        None,
        "sending phone number id",
    ),
    s(
        "whatsapp.api_version",
        "WHATSAPP_API_VERSION",
        Kind::Text,
        Some("v24.0"),
        "Graph API version",
    ),
    s(
        "whatsapp.graph_url",
        "WHATSAPP_GRAPH_URL",
        Kind::Url,
        Some("https://graph.facebook.com"),
        "Graph API base URL",
    ),
    s(
        "whatsapp.timeout_secs",
        "WHATSAPP_TIMEOUT_SECS",
        Kind::Seconds,
        Some("15"),
        "WhatsApp request timeout",
    ),
    s(
        "retention.days",
        "MILD_RETENTION_DAYS",
        Kind::Integer(1),
        Some("30"),
        "days message bodies are kept; delivery records stay",
    ),
];

/// Read from the process environment only, never from the database.
pub const SECRET_ENV: &[&str] = &[
    "RESEND_API_KEY",
    "RESEND_WEBHOOK_SECRET",
    "RESEND_WEBHOOK_SECRET_DELIVERY",
    "RESEND_WEBHOOK_SECRET_BOUNCE",
    "RESEND_WEBHOOK_SECRET_COMPLAINT",
    "SMTP_USERNAME",
    "SMTP_PASSWORD",
    "WHATSAPP_ACCESS_TOKEN",
    "WHATSAPP_APP_SECRET",
    "WHATSAPP_WEBHOOK_VERIFY_TOKEN",
    "MILD_INBOX_JWT_SECRET",
    "MILD_ENCRYPTION_KEY",
    "MILD_ENCRYPTION_OLD_KEYS",
];

/// Per-instance values, from the process environment.
pub const INSTANCE_ENV: &[&str] = &[
    "DATABASE_URL",
    "MILD_HTTP_ADDR",
    "MILD_WORKERS",
    "MILD_WORKER_POLL_SECS",
    "MILD_MIGRATE",
    "RUST_LOG",
];

/// The setting with this key.
pub fn find(key: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.key == key)
}

/// Why a setting was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    /// No such setting.
    #[error("unknown setting {0:?} (see `mild-notify settings list`)")]
    Unknown(String),
    /// The value does not fit the setting.
    #[error("{key}: {message}")]
    Invalid {
        /// The setting.
        key: String,
        /// What is wrong with the value.
        message: String,
    },
}

/// Checks `value` for `setting`; returns it trimmed.
pub fn validate(setting: &Setting, value: &str) -> Result<String, SettingError> {
    let value = value.trim();
    let invalid = |message: String| SettingError::Invalid {
        key: setting.key.to_owned(),
        message,
    };
    if value.is_empty() {
        return Err(invalid(
            "empty value (use `settings unset` for the default)".into(),
        ));
    }
    match setting.kind {
        Kind::Providers(known) => {
            let names: Vec<&str> = value.split(',').map(str::trim).collect();
            if let Some(bad) = names.iter().find(|n| !known.contains(n)) {
                return Err(invalid(format!(
                    "unknown provider {bad:?} (known: {})",
                    known.join(", ")
                )));
            }
            return Ok(names.join(","));
        }
        Kind::Integer(min) => match value.parse::<i64>() {
            Ok(n) if n >= min => {}
            _ => {
                return Err(invalid(format!(
                    "expected a whole number of at least {min}"
                )));
            }
        },
        Kind::Seconds => match value.parse::<f64>() {
            Ok(n) if n > 0.0 && n.is_finite() => {}
            _ => return Err(invalid("expected seconds, e.g. 15 or 0.5".into())),
        },
        Kind::Mailbox => {
            value.parse::<lettre::message::Mailbox>().map_err(|e| {
                invalid(format!(
                    "expected an address like \"Name <user@example.com>\": {e}"
                ))
            })?;
        }
        Kind::Url => match reqwest::Url::parse(value) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => {}
            _ => return Err(invalid("expected an http(s) URL".into())),
        },
        Kind::Choice(choices) => {
            if !choices.contains(&value) {
                return Err(invalid(format!("expected one of {}", choices.join(", "))));
            }
        }
        Kind::Digits => {
            if !value.chars().all(|c| c.is_ascii_digit()) {
                return Err(invalid("expected digits only".into()));
            }
        }
        Kind::Text => {}
    }
    Ok(value.to_owned())
}

/// Stored settings: key -> value.
pub async fn load(db: &impl ConnectionTrait) -> Result<HashMap<String, String>, DbErr> {
    Ok(setting::Entity::find()
        .all(db)
        .await?
        .into_iter()
        .map(|s| (s.key, s.value))
        .collect())
}

/// Tells every instance to reload (PostgreSQL; SQLite has one instance).
/// The payload names the schema, so other deployments ignore it.
pub(crate) async fn announce(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    if db.get_database_backend() == DatabaseBackend::Postgres {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_notify($1, current_schema())",
            [crate::cors::CONFIG_CHANNEL.into()],
        ))
        .await?;
    }
    Ok(())
}

/// Stores a setting after checking it.
pub async fn set(
    db: &impl ConnectionTrait,
    key: &str,
    value: &str,
) -> Result<Result<String, SettingError>, DbErr> {
    let Some(setting) = find(key) else {
        return Ok(Err(SettingError::Unknown(key.to_owned())));
    };
    let value = match validate(setting, value) {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    let upsert = setting::Entity::insert(setting::ActiveModel {
        key: Set(key.to_owned()),
        value: Set(value.clone()),
        updated_at: Set(crate::db_time(Utc::now())),
    })
    .on_conflict(
        OnConflict::column(setting::Column::Key)
            .update_columns([setting::Column::Value, setting::Column::UpdatedAt])
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    let _ = upsert;
    announce(db).await?;
    Ok(Ok(value))
}

/// Removes a stored setting (back to its default); returns whether it was stored.
pub async fn unset(
    db: &impl ConnectionTrait,
    key: &str,
) -> Result<Result<bool, SettingError>, DbErr> {
    if find(key).is_none() {
        return Ok(Err(SettingError::Unknown(key.to_owned())));
    }
    let removed = setting::Entity::delete_many()
        .filter(setting::Column::Key.eq(key))
        .exec(db)
        .await?
        .rows_affected
        > 0;
    announce(db).await?;
    Ok(Ok(removed))
}

/// An [`Env`] for the service: shared settings from `stored` (the
/// database), secrets and per-instance values from `process`. A shared
/// setting in the process environment is ignored.
pub fn layered(stored: HashMap<String, String>, process: Env) -> Env {
    let stored = Arc::new(stored);
    Env::from_fn(move |name| {
        if let Some(setting) = SETTINGS.iter().find(|s| s.var == name) {
            return stored.get(setting.key).cloned();
        }
        if SECRET_ENV.contains(&name) || INSTANCE_ENV.contains(&name) {
            return process.get(name);
        }
        None
    })
}

/// Shared settings found in the process environment, which are ignored
/// now: `(variable, setting key)`, to warn about at startup.
pub fn misplaced_in(process: &Env) -> Vec<(&'static str, &'static str)> {
    SETTINGS
        .iter()
        .filter(|s| process.get(s.var).is_some())
        .map(|s| (s.var, s.key))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_has_a_unique_key_and_variable() {
        let mut keys: Vec<_> = SETTINGS.iter().map(|s| s.key).collect();
        let mut vars: Vec<_> = SETTINGS.iter().map(|s| s.var).collect();
        keys.sort();
        keys.dedup();
        vars.sort();
        vars.dedup();
        assert_eq!((keys.len(), vars.len()), (SETTINGS.len(), SETTINGS.len()));
        for s in SETTINGS {
            assert!(
                !SECRET_ENV.contains(&s.var) && !INSTANCE_ENV.contains(&s.var),
                "{}",
                s.var
            );
            if let Some(default) = s.default {
                validate(s, default).unwrap_or_else(|e| panic!("default of {}: {e}", s.key));
            }
        }
    }

    #[test]
    fn values_are_checked() {
        let v = |key: &str, value: &str| validate(find(key).unwrap(), value);
        assert_eq!(
            v("providers.email", " resend , smtp").unwrap(),
            "resend,smtp"
        );
        assert!(
            v("providers.email", "resend,sendgrid")
                .unwrap_err()
                .to_string()
                .contains("unknown provider \"sendgrid\"")
        );
        assert!(v("providers.whatsapp", "smtp").is_err());
        assert!(v("breaker.failure_threshold", "0").is_err());
        assert!(v("retention.days", "30").is_ok());
        assert!(v("resend.from", "nobody").is_err());
        assert!(v("smtp.tls", "maybe").is_err());
        assert!(v("whatsapp.phone_number_id", "+1555").is_err());
        assert!(v("resend.base_url", "ftp://x").is_err());
        assert!(v("breaker.cooling_secs", "").is_err());
    }

    #[test]
    fn layered_env_keeps_secrets_in_the_process_environment() {
        let process = Env::from_pairs([
            ("RESEND_API_KEY", "re_process"),
            ("RESEND_FROM", "Process <p@example.com>"),
            ("DATABASE_URL", "postgres://x"),
            ("SOMETHING_ELSE", "x"),
        ]);
        let stored = HashMap::from([
            (
                "resend.from".to_owned(),
                "Stored <s@example.com>".to_owned(),
            ),
            // Not a setting: a secret cannot come from the database.
            ("RESEND_API_KEY".to_owned(), "re_stored".to_owned()),
        ]);
        let env = layered(stored, process.clone());
        assert_eq!(
            env.get("RESEND_FROM").as_deref(),
            Some("Stored <s@example.com>")
        );
        assert_eq!(env.get("RESEND_API_KEY").as_deref(), Some("re_process"));
        assert_eq!(env.get("DATABASE_URL").as_deref(), Some("postgres://x"));
        assert_eq!(env.get("SOMETHING_ELSE"), None);
        assert_eq!(env.get("SMTP_HOST"), None);
        assert_eq!(misplaced_in(&process), [("RESEND_FROM", "resend.from")]);
    }
}
