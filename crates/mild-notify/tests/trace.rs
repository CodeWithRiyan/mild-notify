//! Tracing a message from send through every attempt to its final status,
//! and finding messages, on the database in `MILD_TEST_DATABASE_URL`.

mod common;

use std::sync::Arc;

use chrono::{Duration, Utc};
use common::resend::{response as resend_response, sign_now, webhook_body, webhook_secret};
use common::smtp::FakeSmtp;
use common::whatsapp::response as whatsapp_response;
use common::{TestDb, test_db};
use mild_notify::entity::{DeliveryStatus, MessageStatus, message};
use mild_notify::migration::Migrator;
use mild_notify::server::{self, ServerConfig, Service};
use mild_notify::trace::{self, MessageFilter};
use mild_notify::{Channel, Env, Notification, Templates, retention, send};
use sea_orm::EntityTrait;
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);
const ADA: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad);
const EMAIL_ID: &str = "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794";
const WAMID: &str = common::whatsapp::WAMID;

struct Setup {
    db: TestDb,
    service: Service,
    url: String,
    resend: MockServer,
    graph: MockServer,
    smtp: FakeSmtp,
}

async fn setup() -> Setup {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let (resend, graph, smtp) = (
        MockServer::start().await,
        MockServer::start().await,
        FakeSmtp::start().await,
    );
    let smtp_port = smtp.port.to_string();
    common::store_settings(
        &db.conn,
        &[
            ("providers.email", "resend,smtp"),
            ("providers.whatsapp", "whatsapp"),
            ("resend.from", common::resend::MOCK_FROM),
            ("resend.base_url", &resend.uri()),
            ("smtp.host", "127.0.0.1"),
            ("smtp.port", &smtp_port),
            ("smtp.tls", "none"),
            ("smtp.from", common::resend::MOCK_FROM),
            (
                "whatsapp.phone_number_id",
                common::whatsapp::PHONE_NUMBER_ID,
            ),
            ("whatsapp.graph_url", &graph.uri()),
        ],
    )
    .await;
    let secret = webhook_secret();
    let env = Env::from_pairs([
        ("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY),
        ("RESEND_API_KEY", common::resend::MOCK_RESEND_API_KEY),
        ("RESEND_WEBHOOK_SECRET", secret.as_str()),
        ("WHATSAPP_ACCESS_TOKEN", common::whatsapp::MOCK_ACCESS_TOKEN),
    ]);
    let service = server::build(
        &env,
        db.conn.clone(),
        Arc::new(Templates::load().unwrap()),
        &ServerConfig::from_env(&env).unwrap(),
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, service.router.clone()).into_future());
    Setup {
        db,
        service,
        url,
        resend,
        graph,
        smtp,
    }
}

/// A provider that answers `first` once, then `then`.
async fn answers(
    server: &MockServer,
    route: &str,
    first: wiremock::ResponseTemplate,
    then: wiremock::ResponseTemplate,
) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(first)
        .up_to_n_times(1)
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(then)
        .with_priority(2)
        .mount(server)
        .await;
}

// ---- done: one message from send through every attempt to its final status -----------

#[tokio::test]
async fn a_message_is_traced_from_send_through_every_attempt_to_its_final_status() {
    let s = setup().await;
    let worker = &s.service.workers[0];
    // Attempt 1: Resend is down (500), SMTP too (421). Attempt 2: Resend takes it.
    answers(
        &s.resend,
        "/emails",
        resend_response("error_500_application_error"),
        resend_response("send_email_200"),
    )
    .await;
    s.smtp.reject_with(Some("421 4.3.2 Service not available"));

    let id = send(
        &s.db.conn,
        common::cipher(),
        Notification::new(
            ORG,
            UNIT,
            Channel::Email,
            "welcome",
            "Ada <ADA@example.com>",
            "signup-ada",
        )
        .variables(json!({ "name": "Ada Lovelace" }))
        .user(ADA),
    )
    .await
    .unwrap()
    .message_id();

    let t0 = Utc::now();
    let first = worker.run_once_at(t0).await.unwrap();
    assert_eq!(first.retried, 1);
    let second = worker.run_once_at(t0 + Duration::seconds(1)).await.unwrap();
    assert_eq!(second.sent, 1);
    // Resend reports it delivered (the recorded webhook, freshly signed).
    let body = webhook_body("delivered");
    let mut req = reqwest::Client::new()
        .post(format!("{}/webhooks/resend/delivery", s.url))
        .body(body.clone());
    for (k, v) in sign_now(&body) {
        req = req.header(k, v);
    }
    assert_eq!(req.send().await.unwrap().status(), 200);

    let t = trace::trace(&s.db.conn, id)
        .await
        .unwrap()
        .expect("the message");
    assert_eq!(t.message.status, MessageStatus::Sent);
    assert_eq!(t.message.final_status, "delivered");
    assert_eq!(t.message.attempts, 2);
    assert_eq!(t.message.recipient, "a***@e***.com", "masked");
    assert_eq!(t.next_attempt_at, None);

    // Every provider call, with its attempt, response and error.
    let rows: Vec<_> = t
        .attempts
        .iter()
        .map(|a| {
            (
                a.attempt,
                a.provider.as_str(),
                a.status,
                a.provider_message_id.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (Some(1), "resend", DeliveryStatus::Failed, None),
            (Some(1), "smtp", DeliveryStatus::Failed, None),
            (Some(2), "resend", DeliveryStatus::Delivered, Some(EMAIL_ID)),
        ]
    );
    let [resend_down, smtp_down, accepted] = &t.attempts[..] else {
        unreachable!()
    };
    assert_eq!(
        resend_down.response.as_deref(),
        Some(
            r#"500 {"message":"An unexpected error occurred.","name":"application_error","statusCode":500}"#
        )
    );
    assert_eq!(
        resend_down.error.as_deref(),
        Some("transient: resend 500 application_error: An unexpected error occurred.")
    );
    assert!(
        smtp_down.response.as_deref().unwrap().contains("421"),
        "{smtp_down:?}"
    );
    assert!(
        smtp_down
            .error
            .as_deref()
            .unwrap()
            .starts_with("transient: smtp 127.0.0.1:"),
        "{smtp_down:?}"
    );
    assert_eq!(
        accepted.response.as_deref(),
        Some(format!(r#"200 {{"id":"{EMAIL_ID}"}}"#).as_str())
    );
    assert_eq!(accepted.error, None);
    assert!(accepted.delivered_at.is_some());

    // The story, in order.
    let events: Vec<&str> = t.timeline.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(events.len(), 6, "{events:#?}");
    assert_eq!(
        events[0],
        "sent to mild-notify: welcome by email to a***@e***.com"
    );
    assert_eq!(
        events[1],
        "attempt 1: resend failed: transient: resend 500 application_error: An unexpected error occurred."
    );
    assert!(
        events[2].starts_with("attempt 1: smtp failed: transient: smtp 127.0.0.1:"),
        "{}",
        events[2]
    );
    assert!(
        events[2].ends_with("(421): 4.3.2 Service not available"),
        "{}",
        events[2]
    );
    assert_eq!(
        events[3],
        format!("attempt 2: resend accepted it (id {EMAIL_ID})")
    );
    // Resend's report comes after the attempt it is about, whatever its clock says.
    assert_eq!(events[4], "resend reports delivered");
    assert_eq!(events[5], "final status: delivered");

    // ...and it survives retention, without the body.
    assert_eq!(
        retention::run(
            &s.db.conn,
            common::cipher(),
            30,
            Utc::now() + Duration::days(31)
        )
        .await
        .unwrap(),
        1
    );
    let after = trace::trace(&s.db.conn, id).await.unwrap().unwrap();
    assert_eq!(
        after.attempts, t.attempts,
        "every attempt, response and error kept"
    );
    assert_eq!(after.message.final_status, "delivered");
    assert!(after.message.body_deleted_at.is_some());
    assert_eq!(
        after
            .timeline
            .iter()
            .filter(|e| e.event == "body deleted by retention")
            .count(),
        1
    );
    let shown = after.to_json().to_string();
    assert!(
        !shown.contains("Lovelace"),
        "the body is never shown: {shown}"
    );
    let stored = message::Entity::find_by_id(id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.body.is_none() && stored.variables.is_none());
    s.db.cleanup().await;
}

#[tokio::test]
async fn whatsapp_numbers_are_masked_in_the_log_and_after_retention() {
    let s = setup().await;
    let worker = &s.service.workers[0];
    answers(
        &s.graph,
        &format!("/v24.0/{}/messages", common::whatsapp::PHONE_NUMBER_ID),
        whatsapp_response("error_131000_something_went_wrong"),
        whatsapp_response("send_template_200"),
    )
    .await;
    let id = send(
        &s.db.conn,
        common::cipher(),
        Notification::new(
            ORG,
            UNIT,
            Channel::WhatsApp,
            "order_shipped",
            "+62 812-3456-7890",
            "wa-1",
        )
        .variables(
            json!({ "name": "Ada", "order_number": "INV-9", "tracking_url": "https://x/9" }),
        ),
    )
    .await
    .unwrap()
    .message_id();
    let t0 = Utc::now();
    worker.run_once_at(t0).await.unwrap();
    assert_eq!(
        worker
            .run_once_at(t0 + Duration::seconds(1))
            .await
            .unwrap()
            .sent,
        1
    );

    let t = trace::trace(&s.db.conn, id).await.unwrap().unwrap();
    assert_eq!(t.message.recipient, "+62*******7890");
    assert_eq!(t.attempts.len(), 2);
    assert_eq!(t.attempts[1].provider_message_id.as_deref(), Some(WAMID));
    // Meta's answer repeats the number (contacts.input, wa_id): masked.
    let response = t.attempts[1].response.as_deref().unwrap();
    assert!(
        response.contains(r#""wa_id":"+62*******7890""#),
        "{response}"
    );
    let shown = t.to_json().to_string();
    for form in ["6281234567890", "812-3456", "+62 812"] {
        assert!(!shown.contains(form), "{form} visible: {shown}");
    }

    // Retention masks the stored number too; the message is still found by it.
    retention::run(
        &s.db.conn,
        common::cipher(),
        30,
        Utc::now() + Duration::days(31),
    )
    .await
    .unwrap();
    let stored = message::Entity::find_by_id(id)
        .one(&s.db.conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.recipient, "+62*******7890");
    for written in ["+62 812-3456-7890", "6281234567890"] {
        let found = trace::find_messages(
            &s.db.conn,
            common::cipher(),
            &MessageFilter {
                recipient: Some(written.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            found.iter().map(|m| m.id).collect::<Vec<_>>(),
            [id],
            "by {written}"
        );
    }
    let after = trace::trace(&s.db.conn, id).await.unwrap().unwrap();
    assert_eq!(after.attempts.len(), 2, "attempts survive retention");
    assert_eq!(after.message.final_status, "sent");
    s.db.cleanup().await;
}

// ---- finding messages ------------------------------------------------------------------

#[tokio::test]
async fn messages_are_found_by_id_recipient_channel_status_and_date() {
    let s = setup().await;
    Mock::given(method("POST"))
        .respond_with(resend_response("send_email_200"))
        .mount(&s.resend)
        .await;
    let email = |to: &str, key: &str| {
        Notification::new(ORG, UNIT, Channel::Email, "welcome", to, key)
            .variables(json!({ "name": "Ada" }))
    };
    let ada = send(&s.db.conn, common::cipher(), email("ada@example.com", "a"))
        .await
        .unwrap()
        .message_id();
    let bob = send(&s.db.conn, common::cipher(), email("bob@example.com", "b"))
        .await
        .unwrap()
        .message_id();
    s.service.workers[0].run_once().await.unwrap();
    // Still pending: an inbox message for Ada.
    let inbox = send(
        &s.db.conn,
        common::cipher(),
        Notification::new(ORG, UNIT, Channel::Inbox, "welcome", ADA.to_string(), "i")
            .variables(json!({ "name": "Ada" })),
    )
    .await
    .unwrap()
    .message_id();

    let find = |f: MessageFilter| {
        let db = s.db.conn.clone();
        async move {
            trace::find_messages(&db, common::cipher(), &f)
                .await
                .unwrap()
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        find(MessageFilter {
            message_id: Some(bob),
            ..Default::default()
        })
        .await,
        [bob]
    );
    assert_eq!(
        find(MessageFilter {
            recipient: Some("Ada <ADA@Example.com>".into()),
            ..Default::default()
        })
        .await,
        [ada]
    );
    assert_eq!(
        find(MessageFilter {
            channel: Some(Channel::Email),
            ..Default::default()
        })
        .await,
        [bob, ada]
    );
    assert_eq!(
        find(MessageFilter {
            status: Some(MessageStatus::Pending),
            ..Default::default()
        })
        .await,
        [inbox]
    );
    assert_eq!(
        find(MessageFilter {
            status: Some(MessageStatus::Sent),
            channel: Some(Channel::Email),
            ..Default::default()
        })
        .await,
        [bob, ada]
    );
    let now = Utc::now();
    assert_eq!(
        find(MessageFilter {
            from: Some(now - Duration::minutes(5)),
            to: Some(now + Duration::minutes(5)),
            ..Default::default()
        })
        .await,
        [inbox, bob, ada]
    );
    assert!(
        find(MessageFilter {
            to: Some(now - Duration::minutes(5)),
            ..Default::default()
        })
        .await
        .is_empty()
    );
    assert!(
        find(MessageFilter {
            organization_id: Some(Uuid::now_v7()),
            ..Default::default()
        })
        .await
        .is_empty()
    );
    // Paging.
    assert_eq!(
        find(MessageFilter {
            limit: Some(2),
            ..Default::default()
        })
        .await,
        [inbox, bob]
    );
    assert_eq!(
        find(MessageFilter {
            before: Some(bob),
            ..Default::default()
        })
        .await,
        [ada]
    );

    let summary = trace::find_messages(
        &s.db.conn,
        common::cipher(),
        &MessageFilter {
            message_id: Some(ada),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .remove(0);
    assert_eq!(
        (summary.final_status.as_str(), summary.attempts),
        ("sent", 1)
    );
    s.db.cleanup().await;
}

#[tokio::test]
async fn blocked_and_pending_messages_trace_too() {
    let s = setup().await;
    mild_notify::preferences::set(&s.db.conn, ADA, Channel::Email, "welcome", false)
        .await
        .unwrap()
        .unwrap();
    let opted_out = send(
        &s.db.conn,
        common::cipher(),
        Notification::new(ORG, UNIT, Channel::Email, "welcome", "ada@example.com", "o")
            .variables(json!({ "name": "Ada" }))
            .user(ADA),
    )
    .await
    .unwrap()
    .message_id();
    let t = trace::trace(&s.db.conn, opted_out).await.unwrap().unwrap();
    assert_eq!(t.message.final_status, "opted_out");
    assert_eq!(t.attempts.len(), 1);
    assert_eq!(t.attempts[0].attempt, None, "no provider was called");
    assert_eq!(
        t.timeline[1].event,
        "not sent: opted out: the user turned off welcome on email"
    );

    let pending = send(
        &s.db.conn,
        common::cipher(),
        Notification::new(ORG, UNIT, Channel::Email, "welcome", "bob@example.com", "p")
            .variables(json!({ "name": "Bob" })),
    )
    .await
    .unwrap()
    .message_id();
    let t = trace::trace(&s.db.conn, pending).await.unwrap().unwrap();
    assert_eq!(t.message.final_status, "pending");
    assert!(t.next_attempt_at.is_some());
    assert!(
        t.timeline
            .iter()
            .any(|e| e.event == "next attempt due (attempt 1)")
    );
    assert!(
        trace::trace(&s.db.conn, Uuid::now_v7())
            .await
            .unwrap()
            .is_none()
    );
    s.db.cleanup().await;
}
