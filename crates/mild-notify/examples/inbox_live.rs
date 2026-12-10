//! Live inbox demo: the real mild-notify server plus a demo page.
//!
//!     cargo run --example inbox_live        then open http://127.0.0.1:8090
//!
//! The page shows two inboxes side by side, Ada's and Bob's (same
//! organization and unit). Each has its own event stream (`EventSource`).
//! "Send" enqueues an inbox message through `send()` and the outbox like any
//! application would, and it appears in that user's inbox without a reload,
//! only there.
//!
//! The `/demo/*` routes (minting tokens, sending test messages) exist only in
//! this example, never in the server. The database is `target/inbox_demo.db`
//! unless `DATABASE_URL` is set.

use std::sync::Arc;

use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use chrono::Utc;
use mild_notify::inbox::{Claims, InboxAuth};
use mild_notify::server::{self, ServerConfig};
use mild_notify::{Channel, Env, Notification, Templates, db, send};
use sea_orm::DatabaseConnection;
use serde_json::json;
use std::collections::HashMap;
use uuid::Uuid;

const SECRET: &str = "inbox-live-demo-secret-not-for-production";
/// Demo only: real deployments set MILD_ENCRYPTION_KEY (openssl rand -base64 32).
const DEMO_KEY: &str = "ZGVtby1vbmx5LWtleS1ub3QtZm9yLXByb2R1Y3Rpb24=";
const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);

fn user(name: &str) -> Option<Uuid> {
    match name {
        "ada" => Some(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00ad)),
        "bob" => Some(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_00b0)),
        _ => None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt().with_target(false).init();
    let addr = std::env::var("MILD_HTTP_ADDR").unwrap_or_else(|_| "127.0.0.1:8090".into());
    let env = Env::from_pairs([
        ("MILD_INBOX_JWT_SECRET", SECRET.to_owned()),
        ("MILD_WORKER_POLL_SECS", "0.2".to_owned()),
        ("MILD_ENCRYPTION_KEY", DEMO_KEY.to_owned()),
        ("MILD_HTTP_ADDR", addr.clone()),
    ]);
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:target/inbox_demo.db?mode=rwc".into());
    let db = db::connect(&url).await?;
    server::migrate(&db).await?;
    mild_notify::settings::set(&db, "file.outbox_dir", "target/inbox_demo_outbox").await??;

    let templates = Arc::new(Templates::load()?);
    let config = ServerConfig::from_env(&env)?;
    let mut service = server::build(&env, db.clone(), templates, &config).await?;
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    service.spawn_background(stopped);
    for worker in std::mem::take(&mut service.workers) {
        tokio::spawn(async move { worker.run(std::future::pending()).await });
    }

    let auth = Arc::new(InboxAuth::from_env(&env)?);
    let cipher = service.cipher.clone();
    let demo = Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route(
            "/demo/token",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let auth = auth.clone();
                async move {
                    let Some(id) = q.get("user").and_then(|u| user(u)) else {
                        return (StatusCode::NOT_FOUND, "unknown demo user").into_response();
                    };
                    auth.issue(&Claims {
                        user_id: id,
                        organization_id: ORG,
                        unit_id: UNIT,
                        expires_at: Utc::now() + chrono::Duration::hours(1),
                    })
                    .into_response()
                }
            }),
        )
        .route(
            "/demo/send",
            post(move |Query(q): Query<HashMap<String, String>>| {
                let (db, cipher) = (db.clone(), cipher.clone());
                async move { demo_send(db, cipher, q.get("user").cloned()).await }
            }),
        );

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("inbox demo: http://{addr}/");
    axum::serve(listener, service.router.merge(demo)).await?;
    Ok(())
}

/// What an application does: enqueue an inbox message.
async fn demo_send(
    db: DatabaseConnection,
    cipher: Arc<mild_notify::BodyCipher>,
    who: Option<String>,
) -> (StatusCode, String) {
    let Some(id) = who.as_deref().and_then(user) else {
        return (StatusCode::NOT_FOUND, "unknown demo user".to_owned());
    };
    let number = format!("INV-{}", Utc::now().timestamp_millis() % 100_000);
    let n = Notification::new(
        ORG,
        UNIT,
        Channel::Inbox,
        "order_shipped",
        id.to_string(),
        &number,
    )
    .variables(json!({
        "name": who.as_deref().unwrap_or_default(),
        "order_number": number,
        "tracking_url": format!("https://example.com/track/{number}"),
    }));
    match send(&db, &cipher, n).await {
        Ok(outcome) => (StatusCode::ACCEPTED, outcome.message_id().to_string()),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()),
    }
}

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>mild-notify inbox (live)</title>
<style>
  body { font: 15px/1.4 system-ui, sans-serif; margin: 2rem; background: #f6f7f9; color: #1d2330; }
  h1 { font-size: 1.3rem; margin: 0 0 .3rem; }
  p.hint { margin: 0 0 1.5rem; color: #5b6475; }
  .panes { display: flex; gap: 1.5rem; flex-wrap: wrap; }
  .pane { background: #fff; border-radius: 10px; box-shadow: 0 1px 3px #0002; width: 26rem; padding: 1rem 1.2rem; }
  .pane header { display: flex; align-items: center; gap: .6rem; }
  .pane h2 { font-size: 1.05rem; margin: 0; flex: 1; }
  .badge { background: #d92d20; color: #fff; border-radius: 999px; padding: 0 .55rem; font-size: .8rem; min-width: 1rem; text-align: center; }
  .badge.zero { background: #c5cad3; }
  .status { font-size: .75rem; color: #5b6475; }
  .status.live { color: #12805c; }
  button { border: 0; border-radius: 6px; padding: .35rem .7rem; cursor: pointer; background: #2f5bd3; color: #fff; font-size: .85rem; }
  button.secondary { background: #e4e7ec; color: #1d2330; }
  .actions { display: flex; gap: .5rem; margin: .8rem 0; }
  ul { list-style: none; margin: 0; padding: 0; }
  li { border-top: 1px solid #eceef2; padding: .6rem 0; }
  li .title { font-weight: 600; }
  li.unread .title::before { content: "● "; color: #2f5bd3; }
  li .body { color: #444c5c; font-size: .9rem; }
  li .time { color: #8a93a3; font-size: .75rem; }
  li.new { animation: flash 1.5s ease-out; }
  @keyframes flash { from { background: #fff4c2; } to { background: transparent; } }
  .empty { color: #8a93a3; font-size: .9rem; padding: .6rem 0; }
</style>
</head>
<body>
<h1>mild-notify inbox, live</h1>
<p class="hint">Each inbox keeps its own event stream open. Press <b>Send</b>: the message goes through
<code>send()</code>, the outbox and the worker, and shows up here without a reload, only in that user's inbox.</p>
<div class="panes">
  <section class="pane" id="ada"></section>
  <section class="pane" id="bob"></section>
</div>
<script>
const loadedAt = Date.now();
function fmt(iso) { return new Date(iso).toLocaleTimeString(); }
function itemEl(item, fresh) {
  const li = document.createElement('li');
  li.dataset.id = item.id;
  if (!item.read_at) li.classList.add('unread');
  if (fresh) li.classList.add('new');
  li.innerHTML = '<div class="title"></div><div class="body"></div><div class="time"></div>';
  li.querySelector('.title').textContent = item.title;
  li.querySelector('.body').textContent = item.body;
  li.querySelector('.time').textContent = fmt(item.created_at);
  return li;
}
async function pane(user, label) {
  const el = document.getElementById(user);
  el.innerHTML = `<header><h2>${label}</h2><span class="badge">0</span></header>
    <div class="status">connecting…</div>
    <div class="actions"><button class="send">Send ${label} a message</button>
    <button class="secondary read-all">Mark all read</button></div>
    <ul></ul><div class="empty">No messages yet.</div>`;
  const token = await (await fetch(`/demo/token?user=${user}`)).text();
  const auth = { Authorization: `Bearer ${token}` };
  const list = el.querySelector('ul'), badge = el.querySelector('.badge');
  const status = el.querySelector('.status'), empty = el.querySelector('.empty');
  const data = await (await fetch('/inbox', { headers: auth })).json();
  data.items.forEach(i => list.append(itemEl(i, false)));
  empty.hidden = data.items.length > 0;

  const es = new EventSource(`/inbox/stream?access_token=${encodeURIComponent(token)}`);
  es.onopen = () => { status.textContent = 'live'; status.classList.add('live'); };
  es.onerror = () => { status.textContent = 'reconnecting…'; status.classList.remove('live'); };
  es.addEventListener('message', e => {
    const item = JSON.parse(e.data);
    if (!list.querySelector(`[data-id="${item.id}"]`)) list.prepend(itemEl(item, true));
    empty.hidden = true;
  });
  es.addEventListener('unread', e => {
    const n = JSON.parse(e.data).count;
    badge.textContent = n;
    badge.classList.toggle('zero', n === 0);
    if (n === 0) list.querySelectorAll('li.unread').forEach(li => li.classList.remove('unread'));
  });
  el.querySelector('.send').onclick = () => fetch(`/demo/send?user=${user}`, { method: 'POST' });
  el.querySelector('.read-all').onclick = () => fetch('/inbox/read-all', { method: 'POST', headers: auth });
}
pane('ada', 'Ada');
pane('bob', 'Bob');
</script>
</body>
</html>
"#;
