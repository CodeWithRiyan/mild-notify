//! WhatsApp through Meta's test number: the `hello_world` template, which
//! every WhatsApp Business account has, to a number added to the test
//! number's allowed recipients.
//!
//! Needs `WHATSAPP_ACCESS_TOKEN`, `WHATSAPP_PHONE_NUMBER_ID` (the test
//! number's id) and `MILD_LIVE_WHATSAPP_TO` (your phone, international
//! format). `MILD_LIVE_WHATSAPP_TEMPLATE` / `MILD_LIVE_WHATSAPP_LANGUAGE`
//! default to `hello_world` / `en_US`.

use chrono::Utc;
use mild_notify::{Channel, Env, OutgoingMessage, Provider, Rendered, WhatsAppProvider};
use serde_json::json;
use uuid::Uuid;

use crate::harness::{self, Live};

fn hello_world(live: &Live, to: &str) -> OutgoingMessage {
    // Template names and languages are Meta's; the provider sends `kind` as
    // the name and `template_locale` as the language.
    let language: &'static str = live.var_or("MILD_LIVE_WHATSAPP_LANGUAGE", "en_US").leak();
    OutgoingMessage {
        id: Uuid::now_v7(),
        organization_id: Uuid::nil(),
        unit_id: Uuid::nil(),
        idempotency_key: format!("live-{}", Uuid::now_v7()),
        kind: live.var_or("MILD_LIVE_WHATSAPP_TEMPLATE", "hello_world"),
        channel: Channel::WhatsApp,
        recipient: to.to_owned(),
        locale: language.to_owned(),
        template_locale: language,
        // hello_world has no parameters.
        variables: json!({}),
        rendered: Rendered {
            subject: None,
            body: String::new(),
        },
        created_at: Utc::now(),
        attempt: 1,
    }
}

#[tokio::test]
async fn whatsapp_test_number_sends_the_hello_world_template() {
    let Some(live) = harness::start("whatsapp_hello_world") else {
        return;
    };
    live.var("WHATSAPP_ACCESS_TOKEN");
    live.var("WHATSAPP_PHONE_NUMBER_ID");
    let to = live.var("MILD_LIVE_WHATSAPP_TO");
    let whatsapp = WhatsAppProvider::from_env(&Env::process()).expect("WhatsApp settings");

    let delivered = whatsapp
        .deliver(&hello_world(&live, &to))
        .await
        .unwrap_or_else(|e| {
            panic!(
                "Meta refused the message: {}\n(131030 means {} is not in the test number's \
                 recipient list; 190 means the token expired)",
                e.message(),
                mild_notify::mask::phone(&to)
            )
        });
    let wamid = delivered.provider_message_id.expect("Meta returns a wamid");
    assert!(wamid.starts_with("wamid."), "{wamid}");
    // The answer repeats the number; what is stored is masked.
    let response = delivered.response.expect("the answer is kept");
    assert!(response.starts_with("200 "), "{response}");
    let digits: String = to.chars().filter(char::is_ascii_digit).collect();
    assert!(!response.contains(&digits), "masked: {response}");
    eprintln!("accepted by Meta: {wamid}; check the phone for the message");
}

#[tokio::test]
async fn whatsapp_rejecting_the_token_is_a_provider_problem_not_the_message() {
    let Some(live) = harness::start("whatsapp_rejecting_the_token") else {
        return;
    };
    // Nothing is sent: Meta refuses the token first.
    let phone_number_id = live.var("WHATSAPP_PHONE_NUMBER_ID");
    let to = live.var("MILD_LIVE_WHATSAPP_TO");
    let env = Env::from_fn(move |name| match name {
        "WHATSAPP_ACCESS_TOKEN" => Some("EAAnotarealtokenlivecheck".to_owned()),
        "WHATSAPP_PHONE_NUMBER_ID" => Some(phone_number_id.clone()),
        _ => std::env::var(name).ok(),
    });
    let err = WhatsAppProvider::from_env(&env)
        .unwrap()
        .deliver(&hello_world(&live, &to))
        .await
        .expect_err("a made-up token is refused");
    assert!(!err.is_permanent(), "{err:?}");
    assert!(err.message().contains("(190)"), "{}", err.message());
}
