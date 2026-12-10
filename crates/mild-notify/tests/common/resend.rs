//! Resend fixtures (tests/fixtures/resend/*.json) as wiremock responses, and
//! a mock environment for the providers.

use mild_notify::Env;
use serde_json::Value;
use wiremock::ResponseTemplate;

/// Mock credentials. Providers read these through `Env`, the only way keys
/// get in; nothing here can reach the real Resend API.
pub const MOCK_RESEND_API_KEY: &str = "re_mock_0000000000000000";
pub const MOCK_FROM: &str = "Mild Notify <noreply@mild-notify.test>";

pub fn fixture(name: &str) -> Value {
    super::fixtures::json("resend", &format!("{name}.json"))
}

/// The fixture as a wiremock response (status, headers and body).
pub fn response(name: &str) -> ResponseTemplate {
    super::fixtures::response("resend", name)
}

/// Provider settings for a Resend mock at `base_url`, an SMTP server at
/// `smtp_port`, and `extra` (e.g. the provider lists).
pub fn mock_env(base_url: &str, smtp_port: u16, extra: &[(&str, &str)]) -> Env {
    let port = smtp_port.to_string();
    let mut vars = vec![
        ("RESEND_API_KEY", MOCK_RESEND_API_KEY),
        ("RESEND_BASE_URL", base_url),
        ("RESEND_FROM", MOCK_FROM),
        ("SMTP_HOST", "127.0.0.1"),
        ("SMTP_PORT", port.as_str()),
        ("SMTP_TLS", "none"),
        ("SMTP_FROM", MOCK_FROM),
    ];
    vars.extend_from_slice(extra);
    Env::from_pairs(vars.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())))
}

/// A recorded webhook body (`webhook_email_<name>.json`), byte for byte.
pub fn webhook_body(name: &str) -> Vec<u8> {
    super::fixtures::bytes("resend", &format!("webhook_email_{name}.json"))
}

fn signatures() -> Value {
    super::fixtures::json("resend", "webhook_signatures.json")
}

/// The mock `whsec_...` secret the recorded signatures were made with.
pub fn webhook_secret() -> String {
    signatures()["signing_secret"].as_str().unwrap().to_owned()
}

/// The recorded Svix headers of a webhook body (computed with openssl).
pub fn recorded_headers(name: &str) -> (String, i64, String) {
    let h = &signatures()["headers"][format!("webhook_email_{name}.json")];
    (
        h["svix-id"].as_str().unwrap().to_owned(),
        h["svix-timestamp"].as_str().unwrap().parse().unwrap(),
        h["svix-signature"].as_str().unwrap().to_owned(),
    )
}

/// Fresh Svix headers for `body`, signed with the mock secret now.
pub fn sign_now(body: &[u8]) -> [(&'static str, String); 3] {
    let secret = mild_notify::webhook::resend::SigningSecret::parse(&webhook_secret()).unwrap();
    let id = format!("msg_{}", uuid::Uuid::now_v7().simple());
    let ts = chrono::Utc::now().timestamp();
    let sig = secret.sign(&id, ts, body);
    [
        ("svix-id", id),
        ("svix-timestamp", ts.to_string()),
        ("svix-signature", sig),
    ]
}
