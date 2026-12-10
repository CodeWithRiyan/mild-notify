//! Provider settings, read only from environment variables.
//!
//! Secrets (the Resend API key, the SMTP password) have no other way in: there
//! is no constructor that takes them as arguments and nothing is read from
//! files. Tests and CI use mock keys (`re_mock_...`) through [`Env::from_pairs`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A missing or invalid setting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// Required but not set.
    #[error("environment variable {0} is not set")]
    Missing(&'static str),
    /// Set to something unusable.
    #[error("environment variable {var} is invalid: {message}")]
    Invalid {
        /// The variable.
        var: &'static str,
        /// What is wrong with it.
        message: String,
    },
}

type Lookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// A source of environment variables. Empty values count as unset.
#[derive(Clone)]
pub struct Env(Arc<Lookup>);

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Env(..)")
    }
}

impl Env {
    /// The process environment.
    pub fn process() -> Self {
        Env(Arc::new(|name| std::env::var(name).ok()))
    }

    /// Any lookup, e.g. settings layered over the process environment.
    pub fn from_fn(lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Env(Arc::new(lookup))
    }

    /// A fixed environment, e.g. mock keys in tests.
    pub fn from_pairs<K: Into<String>, V: Into<String>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let map: HashMap<String, String> = pairs
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Env(Arc::new(move |name| map.get(name).cloned()))
    }

    /// The value, trimmed; `None` if unset or empty.
    pub fn get(&self, name: &str) -> Option<String> {
        (self.0)(name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    /// The value, or [`ConfigError::Missing`].
    pub fn required(&self, name: &'static str) -> Result<String, ConfigError> {
        self.get(name).ok_or(ConfigError::Missing(name))
    }

    /// The value parsed as `T`; `None` if unset.
    pub fn parsed<T: std::str::FromStr>(&self, name: &'static str) -> Result<Option<T>, ConfigError>
    where
        T::Err: std::fmt::Display,
    {
        self.get(name)
            .map(|v| {
                v.parse().map_err(|e: T::Err| ConfigError::Invalid {
                    var: name,
                    message: format!("{v:?}: {e}"),
                })
            })
            .transpose()
    }

    /// A number of seconds (fractions allowed), or `default` if unset.
    pub fn seconds(&self, name: &'static str, default: Duration) -> Result<Duration, ConfigError> {
        Ok(self
            .parsed::<f64>(name)?
            .map(Duration::from_secs_f64)
            .unwrap_or(default))
    }

    /// A required email address such as `Acme <noreply@acme.example>`.
    pub fn mailbox(&self, name: &'static str) -> Result<lettre::message::Mailbox, ConfigError> {
        let value = self.required(name)?;
        value.parse().map_err(|e| ConfigError::Invalid {
            var: name,
            message: format!("{value:?} is not an address like \"Name <user@example.com>\": {e}"),
        })
    }
}
