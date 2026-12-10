//! Email through Resend's sandbox: `delivered@resend.dev` accepts every
//! message and reports it delivered, without a real mailbox.
//!
//! Needs `RESEND_API_KEY`. `RESEND_FROM` defaults to `onboarding@resend.dev`
//! (works on any account), `MILD_LIVE_EMAIL_TO` to `delivered@resend.dev`.

use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use mild_notify::entity::delivery;
use mild_notify::migration::Migrator;
use mild_notify::{
    Channel, DeliveryStatus, Env, MessageStatus, Notification, OutgoingMessage, PoolConfig,
    Provider, ProviderPool, Rendered, ResendProvider, Templates, Worker, send, trace,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common;
use crate::harness::{self, Live};

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);

/// The process environment, with the sandbox sender as the default `from`.
fn env(live: &Live) -> Env {
    let from = live.var_or("RESEND_FROM", "onboarding@resend.dev");
    Env::from_fn(move |name| match name {
        "RESEND_FROM" => Some(from.clone()),
        _ => std::env::var(name).ok(),
    })
}

#[tokio::test]
async fn resend_sandbox_delivers_a_message_sent_through_the_outbox() {
    let Some(live) = harness::start("resend_sandbox_delivers") else {
        return;
    };
    let key = live.var("RESEND_API_KEY");
    let to = live.var_or("MILD_LIVE_EMAIL_TO", "delivered@resend.dev");
    let resend = ResendProvider::from_env(&env(&live)).expect("Resend settings");

    // The whole path: send() stores and enqueues, the worker renders and
    // calls Resend, the delivery log records the answer.
    let db = common::test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let pool = ProviderPool::new(PoolConfig::default())
        .add(Channel::Email, 1, Arc::new(resend))
        .unwrap();
    let worker = Worker::new(
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        common::cipher_arc(),
        Arc::new(pool),
    );
    let key_for_run = format!("live-{}", Uuid::now_v7());
    let id = send(
        &db.conn,
        common::cipher(),
        Notification::new(ORG, UNIT, Channel::Email, "welcome", &to, key_for_run)
            .variables(json!({ "name": "Live test" })),
    )
    .await
    .unwrap()
    .message_id();

    let stats = worker.run_once().await.unwrap();
    let rows = delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(id))
        .all(&db.conn)
        .await
        .unwrap();
    assert_eq!(stats.sent, 1, "{stats:?}, delivery log: {rows:#?}");
    let row = &rows[0];
    assert_eq!(
        (row.provider.as_str(), row.status, row.attempt),
        ("resend", DeliveryStatus::Sent, Some(1))
    );
    let resend_id = row
        .provider_message_id
        .clone()
        .expect("Resend returns the email id");
    assert!(
        row.provider_response
            .as_deref()
            .is_some_and(|r| r.starts_with("200 ")),
        "{:?}",
        row.provider_response
    );
    let t = trace::trace(&db.conn, id).await.unwrap().unwrap();
    assert_eq!(t.message.status, MessageStatus::Sent);
    assert!(
        !t.message.recipient.contains(&to),
        "the log masks the address: {}",
        t.message.recipient
    );
    eprintln!("sent, Resend id {resend_id}");

    // Resend's own record of it. A sending-only key cannot read emails:
    // then the send above is all this test can check.
    match wait_for_delivery(&live, &key, &resend_id).await {
        Some(event) => assert_eq!(event, "delivered", "Resend's last event for {resend_id}"),
        None => eprintln!(
            "note: this API key cannot read emails (sending access only), \
             so delivery was not confirmed; see the Resend dashboard for {resend_id}"
        ),
    }
    db.cleanup().await;
}

/// Resend's `last_event` for an email once it is final, or `None` when the
/// key may not read emails.
async fn wait_for_delivery(live: &Live, key: &str, id: &str) -> Option<String> {
    let base = live.var_or(
        "RESEND_BASE_URL",
        mild_notify::provider::RESEND_DEFAULT_BASE_URL,
    );
    let url = format!("{}/emails/{id}", base.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let started = Instant::now();
    let mut last = String::from("(none yet)");
    while started.elapsed() < live.wait() {
        let response = client.get(&url).bearer_auth(key).send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == reqwest::StatusCode::UNAUTHORIZED && body["name"] == "restricted_api_key" {
            return None;
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }
        assert!(status.is_success(), "GET /emails/{id}: {status} {body}");
        last = body["last_event"].as_str().unwrap_or_default().to_owned();
        if !matches!(
            last.as_str(),
            "" | "queued" | "scheduled" | "sent" | "delivery_delayed"
        ) {
            return Some(last);
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    panic!(
        "Resend did not report {id} delivered within {:?} (last event: {last}); \
         raise MILD_LIVE_WAIT_SECS if the sandbox is slow",
        live.wait()
    );
}

#[tokio::test]
async fn resend_rejecting_the_key_is_a_provider_problem_not_the_message() {
    let Some(live) = harness::start("resend_rejecting_the_key") else {
        return;
    };
    // No email is sent: Resend refuses the request before anything else.
    live.var("RESEND_API_KEY");
    let base = env(&live);
    let bad = Env::from_fn(move |name| match name {
        "RESEND_API_KEY" => Some("re_not_a_real_key_live_check".to_owned()),
        _ => base.get(name),
    });
    let resend = ResendProvider::from_env(&bad).unwrap();
    let err = resend
        .deliver(&outgoing("delivered@resend.dev"))
        .await
        .expect_err("a made-up key is refused");
    // Transient: the pool fails over and the outbox retries; the message is
    // not marked failed for a configuration problem.
    assert!(!err.is_permanent(), "{err:?}");
    assert!(err.message().starts_with("resend 4"), "{}", err.message());
    assert!(
        !err.message().contains("re_not_a_real_key"),
        "the key is never echoed: {}",
        err.message()
    );
}

fn outgoing(to: &str) -> OutgoingMessage {
    OutgoingMessage {
        id: Uuid::now_v7(),
        organization_id: ORG,
        unit_id: UNIT,
        idempotency_key: format!("live-{}", Uuid::now_v7()),
        kind: "welcome".into(),
        channel: Channel::Email,
        recipient: to.into(),
        locale: "en".into(),
        template_locale: "en",
        variables: json!({ "name": "Live test" }),
        rendered: Rendered {
            subject: Some("mild-notify live test".into()),
            body: "This is a live test of mild-notify.".into(),
        },
        created_at: Utc::now(),
        attempt: 1,
    }
}
