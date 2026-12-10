//! Providers on their own: Resend against wiremock (replaying the recorded
//! fixtures), SMTP against a fake SMTP server, and the pool's routing.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use chrono::Utc;
use common::resend::{MOCK_FROM, MOCK_RESEND_API_KEY, mock_env, response};
use common::smtp::FakeSmtp;
use mild_notify::provider::{BreakerState, PoolError};
use mild_notify::{
    Channel, Delivered, Env, FileProvider, OutgoingMessage, PoolConfig, Provider, ProviderError,
    ProviderPool, ResendProvider, SmtpProvider, Templates,
};
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer};

fn message(channel: Channel, recipient: &str) -> OutgoingMessage {
    let templates = Templates::load().unwrap();
    let (kind, variables) = ("welcome", json!({ "name": "Ada" }));
    OutgoingMessage {
        id: Uuid::now_v7(),
        organization_id: Uuid::now_v7(),
        unit_id: Uuid::now_v7(),
        idempotency_key: "signup-42".into(),
        kind: kind.into(),
        channel,
        recipient: recipient.into(),
        locale: "en-US".into(),
        template_locale: "en",
        variables: variables.clone(),
        rendered: templates.render(kind, channel, "en", &variables).unwrap(),
        created_at: Utc::now(),
        attempt: 1,
    }
}

fn email() -> OutgoingMessage {
    message(Channel::Email, "ada@example.com")
}

async fn resend_at(server: &MockServer) -> ResendProvider {
    ResendProvider::from_env(&mock_env(&server.uri(), 0, &[])).unwrap()
}

// ---- Resend -------------------------------------------------------------------

#[tokio::test]
async fn resend_sends_the_documented_request() {
    let server = MockServer::start().await;
    let msg = email();
    let id = msg.id.to_string();
    Mock::given(method("POST"))
        .and(path("/emails"))
        .and(header(
            "authorization",
            format!("Bearer {MOCK_RESEND_API_KEY}").as_str(),
        ))
        .and(header("content-type", "application/json"))
        .and(header("idempotency-key", id.as_str()))
        .and(body_json(json!({
            "from": MOCK_FROM,
            "to": ["ada@example.com"],
            "subject": "Welcome, Ada!",
            "text": "Hi Ada,\n\nYour account is ready. Thanks for joining us.",
            "headers": {
                "Content-Language": "en-US",
                "X-Mild-Message-Id": id,
                "X-Mild-Idempotency-Key": "signup-42",
            },
            "tags": [
                { "name": "message_id", "value": id },
                { "name": "message_type", "value": "welcome" },
            ],
        })))
        .respond_with(response("send_email_200"))
        .expect(1)
        .mount(&server)
        .await;

    let delivered = resend_at(&server).await.deliver(&msg).await.unwrap();
    assert_eq!(
        delivered.provider_message_id.as_deref(),
        Some("49a3999c-0ce1-4ea6-ab68-afcd6dc2e794")
    );
    let ua = server.received_requests().await.unwrap()[0]
        .headers
        .get("user-agent")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(ua.starts_with("mild-notify/"), "{ua}");
}

/// Every recorded error response: is it the message's fault (permanent, no
/// other provider tried) or the provider's (transient)?
#[tokio::test]
async fn resend_errors_are_classified() {
    let cases = [
        (
            "error_401_missing_api_key",
            false,
            "resend 401 missing_api_key: Missing API key",
        ),
        (
            "error_403_validation_error",
            false,
            "resend 403 validation_error: The example.com domain is not verified",
        ),
        (
            "error_409_concurrent_idempotent_requests",
            false,
            "resend 409 concurrent_idempotent_requests",
        ),
        (
            "error_409_invalid_idempotent_request",
            true,
            "resend 409 invalid_idempotent_request",
        ),
        (
            "error_422_validation_error",
            true,
            "resend 422 validation_error: Invalid `to` field",
        ),
        (
            "error_422_missing_required_field",
            false,
            "resend 422 missing_required_field: Missing `from` field.",
        ),
        (
            "error_429_rate_limit_exceeded",
            false,
            "(ratelimit-limit 2, ratelimit-remaining 0, ratelimit-reset 1s)",
        ),
        (
            "error_429_daily_quota_exceeded",
            false,
            "resend 429 daily_quota_exceeded",
        ),
        (
            "error_500_application_error",
            false,
            "resend 500 application_error: An unexpected error occurred.",
        ),
        (
            "error_502_html",
            false,
            "resend 502: <html><head><title>502 Bad Gateway",
        ),
    ];
    for (fixture, permanent, text) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/emails"))
            .respond_with(response(fixture))
            .expect(1)
            .mount(&server)
            .await;
        let err = resend_at(&server)
            .await
            .deliver(&email())
            .await
            .unwrap_err();
        assert_eq!(err.is_permanent(), permanent, "{fixture}: {err}");
        assert!(err.to_string().contains(text), "{fixture}: {err}");
    }
}

#[tokio::test]
async fn resend_unreachable_is_a_provider_problem() {
    // A port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let provider =
        ResendProvider::from_env(&mock_env(&format!("http://127.0.0.1:{port}"), 0, &[])).unwrap();
    let err = provider.deliver(&email()).await.unwrap_err();
    assert!(!err.is_permanent());
    assert!(
        err.to_string()
            .starts_with("transient: resend request failed"),
        "{err}"
    );
}

#[tokio::test]
async fn resend_rejects_an_invalid_recipient_without_calling_the_api() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response("send_email_200"))
        .expect(0)
        .mount(&server)
        .await;
    let err = resend_at(&server)
        .await
        .deliver(&message(Channel::Email, "not an address"))
        .await
        .unwrap_err();
    assert!(err.is_permanent(), "{err}");
}

#[test]
fn resend_settings_come_from_the_environment() {
    let env = |pairs: &[(&str, &str)]| {
        Env::from_pairs(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    };
    let err = ResendProvider::from_env(&env(&[("RESEND_FROM", MOCK_FROM)])).unwrap_err();
    assert_eq!(
        err.to_string(),
        "environment variable RESEND_API_KEY is not set"
    );
    // Empty counts as unset.
    let err =
        ResendProvider::from_env(&env(&[("RESEND_API_KEY", " "), ("RESEND_FROM", MOCK_FROM)]))
            .unwrap_err();
    assert_eq!(
        err.to_string(),
        "environment variable RESEND_API_KEY is not set"
    );
    let err = ResendProvider::from_env(&env(&[
        ("RESEND_API_KEY", MOCK_RESEND_API_KEY),
        ("RESEND_FROM", "nobody"),
    ]))
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("environment variable RESEND_FROM is invalid"),
        "{err}"
    );

    let provider = ResendProvider::from_env(&env(&[
        ("RESEND_API_KEY", MOCK_RESEND_API_KEY),
        ("RESEND_FROM", MOCK_FROM),
    ]))
    .unwrap();
    let debug = format!("{provider:?}");
    assert!(!debug.contains(MOCK_RESEND_API_KEY), "key leaked: {debug}");
    assert!(debug.contains("https://api.resend.com/emails"), "{debug}");
}

// ---- SMTP -----------------------------------------------------------------------

#[tokio::test]
async fn smtp_delivers_the_rendered_email() {
    let smtp = FakeSmtp::start().await;
    let provider = SmtpProvider::from_env(&mock_env("http://unused", smtp.port, &[])).unwrap();
    let msg = email();

    let delivered = provider.deliver(&msg).await.unwrap();
    assert_eq!(
        delivered.provider_message_id,
        Some(format!("<{}@mild-notify>", msg.id))
    );
    let received = smtp.received();
    assert_eq!(received.len(), 1);
    for needle in [
        "From: \"Mild Notify\" <noreply@mild-notify.test>",
        "To: ada@example.com",
        "Subject: Welcome, Ada!",
        "X-Mild-Idempotency-Key: signup-42",
        "Hi Ada,",
    ] {
        assert!(
            received[0].contains(needle),
            "{needle:?} missing:\n{}",
            received[0]
        );
    }
}

#[tokio::test]
async fn smtp_errors_are_classified() {
    let smtp = FakeSmtp::start().await;
    let provider = SmtpProvider::from_env(&mock_env("http://unused", smtp.port, &[])).unwrap();

    smtp.reject_with(Some("451 4.3.0 Try again later"));
    let err = provider.deliver(&email()).await.unwrap_err();
    assert!(!err.is_permanent(), "{err}");

    smtp.reject_with(Some("550 5.1.1 No such user here"));
    let err = provider.deliver(&email()).await.unwrap_err();
    assert!(err.is_permanent(), "{err}");
    assert!(err.to_string().contains("550"), "{err}");

    smtp.reject_with(Some("530 5.7.0 Authentication required"));
    let err = provider.deliver(&email()).await.unwrap_err();
    assert!(
        !err.is_permanent(),
        "authentication is a provider problem: {err}"
    );

    assert!(smtp.received().is_empty());
}

#[tokio::test]
async fn smtp_unreachable_is_a_provider_problem() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let provider = SmtpProvider::from_env(&mock_env("http://unused", port, &[])).unwrap();
    let err = provider.deliver(&email()).await.unwrap_err();
    assert!(!err.is_permanent(), "{err}");
}

#[test]
fn smtp_settings_come_from_the_environment() {
    let base = |extra: &[(&str, &str)]| mock_env("http://unused", 2525, extra);
    let err = SmtpProvider::from_env(&base(&[("SMTP_USERNAME", "mailer")])).unwrap_err();
    assert_eq!(
        err.to_string(),
        "environment variable SMTP_PASSWORD is not set"
    );
    let err = SmtpProvider::from_env(&base(&[("SMTP_TLS", "maybe")])).unwrap_err();
    assert!(
        err.to_string().contains("expected starttls, tls or none"),
        "{err}"
    );
    let err = SmtpProvider::from_env(&base(&[("SMTP_PORT", "smtp")])).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("environment variable SMTP_PORT is invalid"),
        "{err}"
    );

    let provider = SmtpProvider::from_env(&base(&[
        ("SMTP_USERNAME", "mailer"),
        ("SMTP_PASSWORD", "mock-password"),
    ]))
    .unwrap();
    assert!(!format!("{provider:?}").contains("mock-password"));
}

// ---- pool ---------------------------------------------------------------------

/// Counts calls; answers with `result`.
struct Scripted {
    name: &'static str,
    result: Result<Delivered, ProviderError>,
    calls: AtomicU32,
}

impl Scripted {
    fn new(name: &'static str, result: Result<Delivered, ProviderError>) -> Arc<Self> {
        Arc::new(Self {
            name,
            result,
            calls: AtomicU32::new(0),
        })
    }
    fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        self.name
    }
    fn supports(&self, _: Channel) -> bool {
        true
    }
    async fn deliver(&self, _: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

fn ok() -> Result<Delivered, ProviderError> {
    Ok(Delivered::default())
}
fn down() -> Result<Delivered, ProviderError> {
    Err(ProviderError::transient("down"))
}

#[tokio::test]
async fn pool_tries_providers_by_priority() {
    let (a, b, c) = (
        Scripted::new("a", down()),
        Scripted::new("b", ok()),
        Scripted::new("c", ok()),
    );
    // Added out of order; priority decides.
    let pool = ProviderPool::new(PoolConfig::default())
        .add(Channel::Email, 30, c.clone())
        .unwrap()
        .add(Channel::Email, 10, a.clone())
        .unwrap()
        .add(Channel::Email, 20, b.clone())
        .unwrap();
    assert_eq!(pool.providers(Channel::Email), ["a", "b", "c"]);

    let d = pool.deliver(&email()).await;
    assert_eq!(d.delivered().map(|(p, _)| p), Some("b"));
    assert_eq!(d.attempts.len(), 2);
    assert_eq!((a.calls(), b.calls(), c.calls()), (1, 1, 0));
}

#[tokio::test]
async fn permanent_error_stops_the_search() {
    let bad = Scripted::new("a", Err(ProviderError::permanent("no such mailbox")));
    let next = Scripted::new("b", ok());
    let pool = ProviderPool::new(PoolConfig::default())
        .add(Channel::Email, 1, bad.clone())
        .unwrap()
        .add(Channel::Email, 2, next.clone())
        .unwrap();
    let d = pool.deliver(&email()).await;
    assert_eq!(d.error(), Some(ProviderError::permanent("no such mailbox")));
    assert_eq!(next.calls(), 0);
    // The provider answered, so its circuit stays closed.
    assert_eq!(
        pool.breaker("a").unwrap().state(),
        BreakerState::Closed { failures: 0 }
    );
}

#[tokio::test]
async fn open_circuit_is_skipped() {
    let flaky = Scripted::new("flaky", down());
    let backup = Scripted::new("backup", ok());
    let pool = ProviderPool::new(PoolConfig::default())
        .add(Channel::Email, 1, flaky.clone())
        .unwrap()
        .add(Channel::Email, 2, backup.clone())
        .unwrap();
    for _ in 0..5 {
        assert!(pool.deliver(&email()).await.delivered().is_some());
    }
    assert!(matches!(
        pool.breaker("flaky").unwrap().state(),
        BreakerState::Open { .. }
    ));
    for _ in 0..3 {
        let d = pool.deliver(&email()).await;
        assert_eq!(d.skipped, ["flaky"]);
        assert_eq!(d.delivered().map(|(p, _)| p), Some("backup"));
    }
    assert_eq!((flaky.calls(), backup.calls()), (5, 8));
}

#[tokio::test]
async fn slow_provider_times_out_as_a_provider_problem() {
    struct Slow;
    #[async_trait]
    impl Provider for Slow {
        fn name(&self) -> &str {
            "slow"
        }
        fn supports(&self, _: Channel) -> bool {
            true
        }
        async fn deliver(&self, _: &OutgoingMessage) -> Result<Delivered, ProviderError> {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            Ok(Delivered::default())
        }
    }
    let config = PoolConfig {
        call_timeout: std::time::Duration::from_millis(50),
        ..PoolConfig::default()
    };
    let backup = Scripted::new("backup", ok());
    let pool = ProviderPool::new(config)
        .add(Channel::Email, 1, Arc::new(Slow))
        .unwrap()
        .add(Channel::Email, 2, backup.clone())
        .unwrap();
    let d = pool.deliver(&email()).await;
    assert_eq!(
        d.attempts[0].result,
        Err(ProviderError::transient("slow did not answer within 50ms"))
    );
    assert_eq!(d.delivered().map(|(p, _)| p), Some("backup"));
}

#[test]
fn pool_from_env_orders_providers_and_checks_names() {
    let env = mock_env(
        "http://127.0.0.1:9",
        2525,
        &[
            ("MILD_EMAIL_PROVIDERS", "resend, smtp, file"),
            ("MILD_WHATSAPP_PROVIDERS", "file"),
            ("MILD_BREAKER_COOLING_SECS", "0.25"),
        ],
    );
    let pool = ProviderPool::from_env(&env).unwrap();
    assert_eq!(pool.providers(Channel::Email), ["resend", "smtp", "file"]);
    assert_eq!(pool.providers(Channel::WhatsApp), ["file"]);
    assert_eq!(pool.config().breaker.failure_threshold, 5);
    assert_eq!(
        pool.config().breaker.cooling_period,
        std::time::Duration::from_millis(250)
    );

    // Defaults: the file provider for both channels, no keys needed.
    let pool = ProviderPool::from_env(&Env::from_pairs(Vec::<(String, String)>::new())).unwrap();
    assert_eq!(pool.providers(Channel::Email), ["file"]);
    assert_eq!(pool.providers(Channel::WhatsApp), ["file"]);

    let bad = mock_env(
        "http://x",
        1,
        &[("MILD_EMAIL_PROVIDERS", "resend,sendgrid")],
    );
    assert_eq!(
        ProviderPool::from_env(&bad).unwrap_err(),
        PoolError::UnknownProvider {
            var: "MILD_EMAIL_PROVIDERS",
            name: "sendgrid".into()
        }
    );
    let no_key = Env::from_pairs([("MILD_EMAIL_PROVIDERS", "resend")]);
    assert_eq!(
        ProviderPool::from_env(&no_key).unwrap_err().to_string(),
        "environment variable RESEND_API_KEY is not set"
    );
    let whatsapp_smtp = mock_env("http://x", 1, &[("MILD_WHATSAPP_PROVIDERS", "smtp")]);
    assert_eq!(
        ProviderPool::from_env(&whatsapp_smtp)
            .unwrap_err()
            .to_string(),
        "provider smtp does not support channel whatsapp"
    );
}

#[test]
fn file_provider_shares_one_breaker_across_channels() {
    let file: Arc<dyn Provider> = Arc::new(FileProvider::new("unused"));
    let pool = ProviderPool::single(file.clone());
    assert_eq!(pool.providers(Channel::Email), ["file"]);
    assert_eq!(pool.providers(Channel::WhatsApp), ["file"]);
    // A different provider under the same name is refused.
    let err = pool
        .add(Channel::Email, 2, Arc::new(FileProvider::new("elsewhere")))
        .unwrap_err();
    assert_eq!(err, PoolError::DuplicateName("file".into()));
}
