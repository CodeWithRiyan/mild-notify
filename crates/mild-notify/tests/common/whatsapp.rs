//! WhatsApp fixtures (tests/fixtures/whatsapp) and a mock environment.

use mild_notify::Env;
use serde_json::Value;
use wiremock::ResponseTemplate;

pub const MOCK_ACCESS_TOKEN: &str = "EAAmock0000000000000000";
pub const PHONE_NUMBER_ID: &str = "106540352242922";
pub const VERIFY_TOKEN: &str = "mock-verify-token";
/// The `wamid` in `send_template_200.json` and every status webhook fixture.
pub const WAMID: &str = "wamid.HBgNNjI4MTIzNDU2Nzg5MBUCABEYEjNFQjBDMEI5QTI4RTg2ODlBMQA=";

pub fn response(name: &str) -> ResponseTemplate {
    super::fixtures::response("whatsapp", name)
}

/// A recorded webhook body, byte for byte.
pub fn webhook_body(status: &str) -> Vec<u8> {
    super::fixtures::bytes("whatsapp", &format!("webhook_status_{status}.json"))
}

/// The recorded `X-Hub-Signature-256` of a webhook body (computed with
/// `openssl dgst -hmac`, independently of the code under test).
pub fn recorded_signature(status: &str) -> String {
    let sigs = super::fixtures::json("whatsapp", "webhook_signatures.json");
    sigs["x-hub-signature-256"][format!("webhook_status_{status}.json")]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The mock app secret the recorded signatures were made with.
pub fn app_secret() -> String {
    super::fixtures::json("whatsapp", "webhook_signatures.json")["app_secret"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Signs any body with the mock app secret (for hand-made payloads).
pub fn sign(body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(app_secret().as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// WhatsApp provider and webhook settings pointing at a mock Graph API.
pub fn mock_env(graph_url: &str, extra: &[(&str, &str)]) -> Env {
    let secret = app_secret();
    let mut vars = vec![
        ("WHATSAPP_ACCESS_TOKEN", MOCK_ACCESS_TOKEN),
        ("WHATSAPP_PHONE_NUMBER_ID", PHONE_NUMBER_ID),
        ("WHATSAPP_GRAPH_URL", graph_url),
        ("WHATSAPP_APP_SECRET", secret.as_str()),
        ("WHATSAPP_WEBHOOK_VERIFY_TOKEN", VERIFY_TOKEN),
    ];
    vars.extend_from_slice(extra);
    Env::from_pairs(vars.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())))
}

/// The error fixture's body, for checking error texts.
pub fn error_body(name: &str) -> Value {
    super::fixtures::json("whatsapp", &format!("{name}.json"))["body"].clone()
}
