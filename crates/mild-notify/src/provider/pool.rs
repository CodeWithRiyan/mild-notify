//! Providers per channel, in priority order, each behind a circuit breaker.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::env::{ConfigError, Env};
use super::{
    Delivered, FileProvider, OutgoingMessage, Provider, ProviderError, ResendProvider,
    SmtpProvider, WhatsAppProvider,
};
use crate::entity::Channel;

// ---- circuit breaker ----------------------------------------------------------

/// When a provider's circuit opens and for how long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakerConfig {
    /// Consecutive provider failures that open the circuit.
    pub failure_threshold: u32,
    /// How long an open circuit rejects calls before allowing one trial call.
    pub cooling_period: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            cooling_period: Duration::from_secs(30),
        }
    }
}

impl BreakerConfig {
    /// `MILD_BREAKER_FAILURE_THRESHOLD` (default 5) and
    /// `MILD_BREAKER_COOLING_SECS` (default 30).
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        let defaults = Self::default();
        let failure_threshold = env
            .parsed::<u32>("MILD_BREAKER_FAILURE_THRESHOLD")?
            .unwrap_or(defaults.failure_threshold);
        if failure_threshold == 0 {
            return Err(ConfigError::Invalid {
                var: "MILD_BREAKER_FAILURE_THRESHOLD",
                message: "must be at least 1".into(),
            });
        }
        Ok(Self {
            failure_threshold,
            cooling_period: env.seconds("MILD_BREAKER_COOLING_SECS", defaults.cooling_period)?,
        })
    }
}

/// Where a circuit is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    /// Calls go through. `failures`: consecutive failures so far.
    Closed {
        /// Consecutive failures so far.
        failures: u32,
    },
    /// Calls are rejected until `until`.
    Open {
        /// When a trial call is allowed.
        until: Instant,
    },
    /// One trial call is in flight; its result closes or reopens the circuit.
    HalfOpen {
        /// When the trial call started.
        trial_started: Instant,
    },
}

/// A circuit breaker for one provider:
///
/// ```text
/// closed --(N failures in a row)--> open --(cooling period)--> half-open
/// half-open --(trial succeeds)--> closed; half-open --(trial fails)--> open
/// ```
///
/// Only provider problems ([`ProviderError::transient`]) count as failures.
/// A permanent error means the provider answered, so it counts as a success
/// for the circuit.
#[derive(Debug)]
pub struct CircuitBreaker {
    config: BreakerConfig,
    state: Mutex<BreakerState>,
}

impl CircuitBreaker {
    /// A closed circuit.
    pub fn new(config: BreakerConfig) -> Self {
        Self {
            config,
            state: Mutex::new(BreakerState::Closed { failures: 0 }),
        }
    }

    /// Where the circuit is now.
    pub fn state(&self) -> BreakerState {
        *self.state.lock().unwrap()
    }

    /// Whether a call may go through now. Moves open -> half-open once the
    /// cooling period is over (letting exactly this one call through).
    pub fn try_acquire(&self, now: Instant) -> bool {
        let mut state = self.state.lock().unwrap();
        match *state {
            BreakerState::Closed { .. } => true,
            BreakerState::Open { until } if now >= until => {
                *state = BreakerState::HalfOpen { trial_started: now };
                true
            }
            BreakerState::Open { .. } => false,
            // A trial that never reported back (e.g. its task was cancelled)
            // must not block the provider forever.
            BreakerState::HalfOpen { trial_started }
                if now.duration_since(trial_started) >= self.config.cooling_period =>
            {
                *state = BreakerState::HalfOpen { trial_started: now };
                true
            }
            BreakerState::HalfOpen { .. } => false,
        }
    }

    /// The provider answered: closes the circuit.
    pub fn record_success(&self) {
        *self.state.lock().unwrap() = BreakerState::Closed { failures: 0 };
    }

    /// The provider had a problem: counts towards opening the circuit, or reopens it after a failed trial.
    pub fn record_failure(&self, now: Instant) {
        let mut state = self.state.lock().unwrap();
        let open = BreakerState::Open {
            until: now + self.config.cooling_period,
        };
        *state = match *state {
            BreakerState::Closed { failures } if failures + 1 >= self.config.failure_threshold => {
                open
            }
            BreakerState::Closed { failures } => BreakerState::Closed {
                failures: failures + 1,
            },
            BreakerState::HalfOpen { .. } | BreakerState::Open { .. } => open,
        };
    }
}

// ---- clock ------------------------------------------------------------------------

/// Where circuit breakers get the time. The system clock in production; a
/// [`ManualClock`] in tests, so "the cooling period has passed" does not
/// depend on how fast the machine is.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> Instant + Send + Sync>);

impl Clock {
    /// The real clock.
    pub fn system() -> Self {
        Clock(Arc::new(Instant::now))
    }

    /// The time now.
    pub fn now(&self) -> Instant {
        (self.0)()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock")
    }
}

/// A clock that only moves when told to.
#[derive(Clone, Debug)]
pub struct ManualClock(Arc<Mutex<Instant>>);

impl Default for ManualClock {
    fn default() -> Self {
        ManualClock(Arc::new(Mutex::new(Instant::now())))
    }
}

impl ManualClock {
    /// Moves the clock forward.
    pub fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }

    /// A [`Clock`] reading this manual clock.
    pub fn clock(&self) -> Clock {
        let now = self.0.clone();
        Clock(Arc::new(move || *now.lock().unwrap()))
    }
}

// ---- pool -----------------------------------------------------------------------

/// How the pool treats its providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    /// When a provider's circuit opens.
    pub breaker: BreakerConfig,
    /// Upper bound for one provider call; a slower call counts as a provider
    /// failure. Keep `call_timeout` times the number of providers of a channel
    /// below the worker's lease.
    pub call_timeout: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            breaker: BreakerConfig::default(),
            call_timeout: Duration::from_secs(20),
        }
    }
}

impl PoolConfig {
    /// [`BreakerConfig::from_env`] plus `MILD_PROVIDER_TIMEOUT_SECS` (default 20).
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        Ok(Self {
            breaker: BreakerConfig::from_env(env)?,
            call_timeout: env.seconds("MILD_PROVIDER_TIMEOUT_SECS", Duration::from_secs(20))?,
        })
    }
}

/// Why a pool could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PoolError {
    /// A provider was added for a channel it does not deliver.
    #[error("provider {provider} does not support channel {channel}")]
    Unsupported {
        /// The provider's name.
        provider: String,
        /// The channel.
        channel: Channel,
    },
    /// Two different providers have the same name; names identify
    /// providers in the delivery log and their circuit breakers.
    #[error("two different providers are named {0:?}")]
    DuplicateName(String),
    /// A provider list names a provider that does not exist.
    #[error("unknown provider {name:?} in {var} (known: file, resend, smtp, whatsapp)")]
    UnknownProvider {
        /// The list's variable, e.g. `MILD_EMAIL_PROVIDERS`.
        var: &'static str,
        /// The unknown name.
        name: String,
    },
    /// A provider's settings are missing or invalid.
    #[error(transparent)]
    Config(#[from] ConfigError),
}

struct Entry {
    priority: u32,
    provider: Arc<dyn Provider>,
    breaker: Arc<CircuitBreaker>,
}

/// One provider call made while delivering a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// The provider's name.
    pub provider: String,
    /// What it answered.
    pub result: Result<Delivered, ProviderError>,
}

/// Everything the pool did for one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolDelivery {
    /// Provider calls, in order. The last one decides the outcome.
    pub attempts: Vec<Attempt>,
    /// Providers passed over because their circuit was open.
    pub skipped: Vec<String>,
}

impl PoolDelivery {
    /// The provider that accepted the message.
    pub fn delivered(&self) -> Option<(&str, &Delivered)> {
        match self.attempts.last() {
            Some(Attempt {
                provider,
                result: Ok(d),
            }) => Some((provider, d)),
            _ => None,
        }
    }

    /// Why the message was not delivered, if it was not.
    pub fn error(&self) -> Option<ProviderError> {
        match self.attempts.last() {
            Some(Attempt { result: Ok(_), .. }) => None,
            Some(Attempt { result: Err(e), .. }) if e.is_permanent() => Some(e.clone()),
            _ => {
                let mut why = String::from("no provider delivered the message");
                if !self.skipped.is_empty() {
                    why.push_str(&format!(" (circuit open: {})", self.skipped.join(", ")));
                }
                if self.attempts.is_empty() && self.skipped.is_empty() {
                    why = "no provider is configured for this channel".into();
                }
                Some(ProviderError::transient(why))
            }
        }
    }
}

/// A pool that can be replaced while workers use it (settings changed).
#[derive(Clone)]
pub struct SharedPool(Arc<std::sync::RwLock<Arc<ProviderPool>>>);

impl SharedPool {
    /// A shared pool starting with `pool`.
    pub fn new(pool: Arc<ProviderPool>) -> Self {
        SharedPool(Arc::new(std::sync::RwLock::new(pool)))
    }

    /// The pool to use now (a call in progress keeps the one it started with).
    pub fn current(&self) -> Arc<ProviderPool> {
        self.0.read().unwrap().clone()
    }

    /// Replaces the pool. Circuit breakers start over with the new pool.
    pub fn replace(&self, pool: Arc<ProviderPool>) {
        *self.0.write().unwrap() = pool;
    }
}

impl std::fmt::Debug for SharedPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.current().fmt(f)
    }
}

/// Providers per channel, tried in priority order (lowest number first).
///
/// A provider whose circuit is open is skipped. On a provider problem (a
/// transient error) the next provider is tried right away. A permanent error
/// (the message itself is undeliverable) stops the search. Circuits are per
/// provider and shared by every worker that uses this pool.
pub struct ProviderPool {
    config: PoolConfig,
    clock: Clock,
    routes: HashMap<Channel, Vec<Entry>>,
    breakers: HashMap<String, (Arc<dyn Provider>, Arc<CircuitBreaker>)>,
}

impl std::fmt::Debug for ProviderPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let routes: HashMap<String, Vec<String>> = self
            .routes
            .iter()
            .map(|(c, es)| {
                (
                    c.to_string(),
                    es.iter()
                        .map(|e| format!("{}:{}", e.priority, e.provider.name()))
                        .collect(),
                )
            })
            .collect();
        f.debug_struct("ProviderPool")
            .field("routes", &routes)
            .field("config", &self.config)
            .finish()
    }
}

impl ProviderPool {
    /// An empty pool; add providers with [`add`](Self::add).
    pub fn new(config: PoolConfig) -> Self {
        Self {
            config,
            clock: Clock::system(),
            routes: HashMap::new(),
            breakers: HashMap::new(),
        }
    }

    /// Adds `provider` for `channel` at `priority` (lower goes first; equal
    /// priorities keep the order they were added in). Adding the same provider
    /// to several channels shares one circuit breaker.
    pub fn add(
        mut self,
        channel: Channel,
        priority: u32,
        provider: Arc<dyn Provider>,
    ) -> Result<Self, PoolError> {
        let name = provider.name().to_owned();
        if !provider.supports(channel) {
            return Err(PoolError::Unsupported {
                provider: name,
                channel,
            });
        }
        let breaker = match self.breakers.get(&name) {
            Some((existing, breaker)) if Arc::ptr_eq(existing, &provider) => breaker.clone(),
            Some(_) => return Err(PoolError::DuplicateName(name)),
            None => {
                let breaker = Arc::new(CircuitBreaker::new(self.config.breaker.clone()));
                self.breakers
                    .insert(name, (provider.clone(), breaker.clone()));
                breaker
            }
        };
        let entries = self.routes.entry(channel).or_default();
        entries.push(Entry {
            priority,
            provider,
            breaker,
        });
        entries.sort_by_key(|e| e.priority);
        Ok(self)
    }

    /// One provider for every channel it supports.
    pub fn single(provider: Arc<dyn Provider>) -> Self {
        let mut pool = Self::new(PoolConfig::default());
        for channel in Channel::ALL {
            if provider.supports(channel) {
                pool = pool
                    .add(channel, 1, provider.clone())
                    .expect("supported channel");
            }
        }
        pool
    }

    /// Builds the pool from the environment. Provider lists are in priority order:
    ///
    /// - `MILD_EMAIL_PROVIDERS`, e.g. `resend,smtp,file` (default `file`)
    /// - `MILD_WHATSAPP_PROVIDERS` (default `file`)
    ///
    /// Each provider reads its own variables ([`ResendProvider`],
    /// [`SmtpProvider`], [`WhatsAppProvider`], `MILD_FILE_OUTBOX_DIR` for
    /// [`FileProvider`]), and the
    /// breaker and timeout come from [`PoolConfig::from_env`].
    pub fn from_env(env: &Env) -> Result<Self, PoolError> {
        let mut pool = Self::new(PoolConfig::from_env(env)?);
        let mut built: HashMap<String, Arc<dyn Provider>> = HashMap::new();
        for (channel, var) in [
            (Channel::Email, "MILD_EMAIL_PROVIDERS"),
            (Channel::WhatsApp, "MILD_WHATSAPP_PROVIDERS"),
        ] {
            let list = env.get(var).unwrap_or_else(|| "file".to_owned());
            for (i, name) in list
                .split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .enumerate()
            {
                let provider = match built.get(name) {
                    Some(p) => p.clone(),
                    None => {
                        let p: Arc<dyn Provider> = match name {
                            "file" => Arc::new(FileProvider::new(
                                env.get("MILD_FILE_OUTBOX_DIR")
                                    .unwrap_or_else(|| super::DEFAULT_OUTBOX_DIR.to_owned()),
                            )),
                            "resend" => Arc::new(ResendProvider::from_env(env)?),
                            "smtp" => Arc::new(SmtpProvider::from_env(env)?),
                            "whatsapp" => Arc::new(WhatsAppProvider::from_env(env)?),
                            other => {
                                return Err(PoolError::UnknownProvider {
                                    var,
                                    name: other.to_owned(),
                                });
                            }
                        };
                        built.insert(name.to_owned(), p.clone());
                        p
                    }
                };
                pool = pool.add(channel, i as u32 + 1, provider)?;
            }
        }
        Ok(pool)
    }

    /// Uses `clock` for the circuit breakers (tests).
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Its configuration.
    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    /// Provider names for `channel`, in the order they are tried.
    pub fn providers(&self, channel: Channel) -> Vec<&str> {
        self.routes
            .get(&channel)
            .map(|es| es.iter().map(|e| e.provider.name()).collect())
            .unwrap_or_default()
    }

    /// The circuit breaker of a provider, by name.
    pub fn breaker(&self, provider: &str) -> Option<&CircuitBreaker> {
        self.breakers.get(provider).map(|(_, b)| b.as_ref())
    }

    /// Most providers any channel has (for sizing the worker's lease).
    pub fn max_chain_len(&self) -> usize {
        self.routes.values().map(Vec::len).max().unwrap_or(0)
    }

    /// Delivers `message` through the providers of its channel, in order (see the type's docs); returns every call made.
    pub async fn deliver(&self, message: &OutgoingMessage) -> PoolDelivery {
        let mut delivery = PoolDelivery {
            attempts: Vec::new(),
            skipped: Vec::new(),
        };
        for entry in self.routes.get(&message.channel).into_iter().flatten() {
            let name = entry.provider.name().to_owned();
            if !entry.breaker.try_acquire(self.clock.now()) {
                tracing::debug!(provider = name, "circuit open, skipping provider");
                delivery.skipped.push(name);
                continue;
            }
            let result = match tokio::time::timeout(
                self.config.call_timeout,
                entry.provider.deliver(message),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(ProviderError::transient(format!(
                    "{name} did not answer within {:?}",
                    self.config.call_timeout
                ))),
            };
            let stop = match &result {
                Ok(_) => {
                    entry.breaker.record_success();
                    true
                }
                Err(e) if e.is_permanent() => {
                    entry.breaker.record_success();
                    true
                }
                Err(e) => {
                    entry.breaker.record_failure(self.clock.now());
                    if let BreakerState::Open { .. } = entry.breaker.state() {
                        tracing::warn!(provider = name, error = %e, "circuit opened");
                    }
                    false
                }
            };
            delivery.attempts.push(Attempt {
                provider: name,
                result,
            });
            if stop {
                break;
            }
        }
        delivery
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breaker(threshold: u32, cooling_ms: u64) -> CircuitBreaker {
        CircuitBreaker::new(BreakerConfig {
            failure_threshold: threshold,
            cooling_period: Duration::from_millis(cooling_ms),
        })
    }

    #[test]
    fn opens_after_threshold_consecutive_failures() {
        let b = breaker(5, 1000);
        let t = Instant::now();
        for n in 1..=4 {
            b.record_failure(t);
            assert_eq!(b.state(), BreakerState::Closed { failures: n });
            assert!(b.try_acquire(t));
        }
        b.record_failure(t);
        assert_eq!(
            b.state(),
            BreakerState::Open {
                until: t + Duration::from_millis(1000)
            }
        );
        assert!(!b.try_acquire(t + Duration::from_millis(999)));
    }

    #[test]
    fn a_success_resets_the_count() {
        let b = breaker(5, 1000);
        let t = Instant::now();
        for _ in 0..4 {
            b.record_failure(t);
        }
        b.record_success();
        for _ in 0..4 {
            b.record_failure(t);
        }
        assert_eq!(b.state(), BreakerState::Closed { failures: 4 });
    }

    #[test]
    fn half_open_allows_one_trial_after_cooling() {
        let b = breaker(1, 1000);
        let t = Instant::now();
        b.record_failure(t);
        let later = t + Duration::from_millis(1000);
        assert!(b.try_acquire(later), "trial call");
        assert_eq!(
            b.state(),
            BreakerState::HalfOpen {
                trial_started: later
            }
        );
        assert!(!b.try_acquire(later), "only one trial at a time");

        // Trial fails: open again for a full cooling period.
        b.record_failure(later);
        assert!(!b.try_acquire(later + Duration::from_millis(999)));
        // Next trial succeeds: closed.
        let again = later + Duration::from_millis(1000);
        assert!(b.try_acquire(again));
        b.record_success();
        assert_eq!(b.state(), BreakerState::Closed { failures: 0 });
        assert!(b.try_acquire(again));
    }

    #[test]
    fn abandoned_trial_does_not_block_forever() {
        let b = breaker(1, 1000);
        let t = Instant::now();
        b.record_failure(t);
        assert!(b.try_acquire(t + Duration::from_secs(1)));
        // The trial never reports back.
        assert!(!b.try_acquire(t + Duration::from_millis(1500)));
        assert!(b.try_acquire(t + Duration::from_secs(2)));
    }
}
