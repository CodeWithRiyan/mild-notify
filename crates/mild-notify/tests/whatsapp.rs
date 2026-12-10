//! WhatsAppProvider against a wiremock Graph API replaying the recorded
//! fixtures (tests/fixtures/whatsapp).

mod common;

use chrono::Utc;
use common::whatsapp::{MOCK_ACCESS_TOKEN, PHONE_NUMBER_ID, WAMID, mock_env, response};
use mild_notify::{
    Channel, Env, OutgoingMessage, Provider, ProviderPool, Templates, WhatsAppProvider,
};
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer};

fn order_shipped(recipient: &str) -> OutgoingMessage {
    let variables = json!({
        "name": "Ada",
        "order_number": "INV-42",
        "tracking_url": "https://example.com/t/42",
    });
    OutgoingMessage {
        id: Uuid::now_v7(),
        organization_id: Uuid::now_v7(),
        unit_id: Uuid::now_v7(),
        idempotency_key: "order-42".into(),
        kind: "order_shipped".into(),
        channel: Channel::WhatsApp,
        recipient: recipient.into(),
        locale: "id-ID".into(),
        template_locale: "id",
        rendered: Templates::load()
            .unwrap()
            .render("order_shipped", Channel::WhatsApp, "id", &variables)
            .unwrap(),
        variables,
        created_at: Utc::now(),
        attempt: 1,
    }
}

fn provider(server: &MockServer) -> WhatsAppProvider {
    WhatsAppProvider::from_env(&mock_env(&server.uri(), &[])).unwrap()
}

#[tokio::test]
async fn sends_a_template_message_and_returns_the_wamid() {
    let server = MockServer::start().await;
    let msg = order_shipped("+62 812-3456-7890");
    Mock::given(method("POST"))
        .and(path(format!("/v24.0/{PHONE_NUMBER_ID}/messages")))
        .and(header("authorization", format!("Bearer {MOCK_ACCESS_TOKEN}").as_str()))
        .and(header("content-type", "application/json"))
        .and(body_json(json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": "6281234567890",
            "type": "template",
            "template": {
                "name": "order_shipped",
                "language": { "code": "id" },
                "components": [{
                    "type": "body",
                    "parameters": [
                        { "type": "text", "parameter_name": "name", "text": "Ada" },
                        { "type": "text", "parameter_name": "order_number", "text": "INV-42" },
                        { "type": "text", "parameter_name": "tracking_url", "text": "https://example.com/t/42" },
                    ],
                }],
            },
            "biz_opaque_callback_data": msg.id.to_string(),
        })))
        .respond_with(response("send_template_200"))
        .expect(1)
        .mount(&server)
        .await;

    let delivered = provider(&server).deliver(&msg).await.unwrap();
    assert_eq!(delivered.provider_message_id.as_deref(), Some(WAMID));
}

#[tokio::test]
async fn api_version_and_graph_url_come_from_the_environment() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/v26.0/{PHONE_NUMBER_ID}/messages")))
        .respond_with(response("send_template_200"))
        .expect(1)
        .mount(&server)
        .await;
    let p = WhatsAppProvider::from_env(&mock_env(
        &server.uri(),
        &[("WHATSAPP_API_VERSION", "v26.0")],
    ))
    .unwrap();
    p.deliver(&order_shipped("6281234567890")).await.unwrap();
}

#[tokio::test]
async fn errors_are_classified() {
    let cases = [
        (
            "error_131030_recipient_not_allowed",
            true,
            "whatsapp 400 (131030): (#131030) Recipient phone number not in allowed list",
        ),
        (
            "error_132001_template_not_found",
            true,
            "whatsapp 404 (132001)",
        ),
        (
            "error_132000_parameter_mismatch",
            true,
            "does not match the expected number of params (3)",
        ),
        (
            "error_190_access_token_expired",
            false,
            "whatsapp 401 (190): Error validating access token",
        ),
        (
            "error_130429_rate_limit",
            false,
            "whatsapp 400 (130429): (#130429) Rate limit hit",
        ),
        (
            "error_131056_pair_rate_limit",
            false,
            "whatsapp 400 (131056)",
        ),
        (
            "error_131000_something_went_wrong",
            false,
            "[fbtrace_id AbCdEfGhIjKlMnOpQrStUvW]",
        ),
    ];
    for (fixture, permanent, text) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response(fixture))
            .expect(1)
            .mount(&server)
            .await;
        let err = provider(&server)
            .deliver(&order_shipped("6281234567890"))
            .await
            .unwrap_err();
        assert_eq!(err.is_permanent(), permanent, "{fixture}: {err}");
        assert!(err.to_string().contains(text), "{fixture}: {err}");
    }
}

#[tokio::test]
async fn invalid_number_fails_without_calling_the_api() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response("send_template_200"))
        .expect(0)
        .mount(&server)
        .await;
    let err = provider(&server)
        .deliver(&order_shipped("ada@example.com"))
        .await
        .unwrap_err();
    assert!(err.is_permanent(), "{err}");
}

#[tokio::test]
async fn unreachable_graph_api_is_a_provider_problem() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let p =
        WhatsAppProvider::from_env(&mock_env(&format!("http://127.0.0.1:{port}"), &[])).unwrap();
    let err = p
        .deliver(&order_shipped("6281234567890"))
        .await
        .unwrap_err();
    assert!(!err.is_permanent(), "{err}");
}

#[test]
fn settings_come_from_the_environment() {
    let env = |pairs: &[(&str, &str)]| {
        Env::from_pairs(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    };
    assert_eq!(
        WhatsAppProvider::from_env(&env(&[("WHATSAPP_PHONE_NUMBER_ID", PHONE_NUMBER_ID)]))
            .unwrap_err()
            .to_string(),
        "environment variable WHATSAPP_ACCESS_TOKEN is not set"
    );
    let err = WhatsAppProvider::from_env(&env(&[
        ("WHATSAPP_ACCESS_TOKEN", MOCK_ACCESS_TOKEN),
        ("WHATSAPP_PHONE_NUMBER_ID", "+15550783881"),
    ]))
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("expected the numeric phone number id"),
        "{err}"
    );

    let p = WhatsAppProvider::from_env(&env(&[
        ("WHATSAPP_ACCESS_TOKEN", MOCK_ACCESS_TOKEN),
        ("WHATSAPP_PHONE_NUMBER_ID", PHONE_NUMBER_ID),
    ]))
    .unwrap();
    let debug = format!("{p:?}");
    assert!(!debug.contains(MOCK_ACCESS_TOKEN), "token leaked: {debug}");
    assert!(
        debug.contains("https://graph.facebook.com/v24.0/106540352242922/messages"),
        "{debug}"
    );
}

#[test]
fn pool_from_env_knows_whatsapp() {
    let env = mock_env(
        "http://127.0.0.1:9",
        &[("MILD_WHATSAPP_PROVIDERS", "whatsapp,file")],
    );
    let pool = ProviderPool::from_env(&env).unwrap();
    assert_eq!(pool.providers(Channel::WhatsApp), ["whatsapp", "file"]);
    let bad = mock_env("http://x", &[("MILD_EMAIL_PROVIDERS", "whatsapp")]);
    assert_eq!(
        ProviderPool::from_env(&bad).unwrap_err().to_string(),
        "provider whatsapp does not support channel email"
    );
}
