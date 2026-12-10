//! The pages. Plain HTML forms: every change is a POST that redirects to a
//! page showing the result.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chrono::{DateTime, NaiveTime, Utc};
use mild_notify::inbox::{Scope, store};
use mild_notify::replay::ReplayError;
use mild_notify::templates::{LOCALES, NOTIFICATION_TYPES, NotificationType};
use mild_notify::trace::{self, MessageFilter, MessageSummary};
use mild_notify::{Channel, MessageStatus, Notification, ReplayOutcome, SendOutcome, preferences};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{App, DemoUser, ORG, UNIT, USERS, display_path, user};

type AppState = State<Arc<App>>;

/// The cookie naming who "you" are on the inbox and preferences pages.
const ME_COOKIE: &str = "starter_user";

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/as", post(switch_user))
        .route("/send", get(send_page).post(send_message))
        .route("/my/inbox", get(inbox_page))
        .route("/my/inbox/read-all", post(inbox_read_all))
        .route("/my/inbox/{id}/read", post(inbox_read))
        .route("/log", get(log_page))
        .route("/log/{id}", get(trace_page))
        .route("/log/{id}/replay", post(replay_message))
        .route(
            "/my/preferences",
            get(preferences_page).post(save_preferences),
        )
        .route("/my/preferences/quiet-hours", post(save_quiet_hours))
        .route("/outbox", get(outbox_page))
        .route("/outbox/{name}", get(outbox_file))
        .layer(middleware::from_fn(same_origin_posts))
        .with_state(app)
}

// ---- plumbing ------------------------------------------------------------------------

/// A page that could not be shown.
pub struct PageError(StatusCode, String);

impl<E: std::fmt::Display> From<E> for PageError {
    fn from(e: E) -> Self {
        PageError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Error</title>\
             <h1>{}</h1><p>{}</p><p><a href=\"/\">Home</a>",
            self.0,
            escape(&self.1)
        );
        (self.0, Html(body)).into_response()
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn not_found(what: impl Into<String>) -> PageError {
    PageError(StatusCode::NOT_FOUND, what.into())
}

type PageResult = Result<Response, PageError>;

/// Refuses a form posted from another site (the pages have no login, so a
/// page elsewhere must not be able to press their buttons).
async fn same_origin_posts(request: Request, next: Next) -> Response {
    if request.method() == Method::POST {
        let headers = request.headers();
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
        if let Some(origin) = headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
            let own = host.is_some_and(|h| origin == format!("http://{h}"));
            if !own {
                return (StatusCode::FORBIDDEN, "cross-site form post refused").into_response();
            }
        }
    }
    next.run(request).await
}

/// Who "you" are: the cookie, or Ada.
fn me(headers: &HeaderMap) -> &'static DemoUser {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix(ME_COOKIE)?.strip_prefix('='))
        .find_map(user)
        .unwrap_or(&USERS[0])
}

fn scope(u: &DemoUser) -> Scope {
    Scope {
        user_id: u.id,
        organization_id: ORG,
        unit_id: UNIT,
    }
}

fn when(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn notice_text(code: &str) -> Option<&'static str> {
    Some(match code {
        "sent" => "Sent to mild-notify.",
        "queued" => "Queued. The worker sends it within a second; this page refreshes until then.",
        "waiting" => "Queued. It waits for the end of the user's quiet hours (see the timeline).",
        "duplicate" => "Already sent with this idempotency key: this is the earlier message.",
        "replayed" => "Queued again.",
        "replay_suppressed" => "Not replayed: the address is on the suppression list now.",
        "replay_opted_out" => "Not replayed: the user still has this turned off.",
        "not_replayable" => "Only failed, suppressed or opted-out messages can be replayed.",
        "body_deleted" => "Not replayed: retention already deleted its body.",
        "prefs_saved" => "Preferences saved.",
        "quiet_saved" => "Quiet hours saved.",
        "quiet_cleared" => "Quiet hours cleared.",
        "read" => "Marked as read.",
        "all_read" => "Everything marked as read.",
        _ => return None,
    })
}

#[derive(Deserialize, Default)]
struct NoticeQuery {
    notice: Option<String>,
}

/// Renders `view` inside the layout: `page` plus what every page shows.
async fn render(
    app: &App,
    headers: &HeaderMap,
    view: &str,
    active: &str,
    notice: Option<&str>,
    page: Value,
) -> PageResult {
    let me = me(headers);
    let unread = store::unread_count(&app.db, scope(me)).await?;
    let mut context = Map::new();
    context.insert("active".into(), json!(active));
    context.insert("me".into(), user_json(me));
    context.insert("users".into(), USERS.iter().map(user_json).collect());
    context.insert("unread".into(), json!(unread));
    context.insert("notice".into(), json!(notice.and_then(notice_text)));
    context.insert("dev_secrets".into(), json!(app.dev_secrets));
    if let Value::Object(fields) = page {
        context.extend(fields);
    }
    Ok(Html(app.views.render(view, Value::Object(context))?).into_response())
}

fn user_json(u: &DemoUser) -> Value {
    json!({
        "key": u.key,
        "name": u.name,
        "id": u.id,
        "email": u.email,
        "phone": u.phone,
        "time_zone": u.time_zone,
    })
}

fn see_other(to: String) -> Response {
    Redirect::to(&to).into_response()
}

// ---- home and "you are" ----------------------------------------------------------------

async fn home(State(app): AppState, headers: HeaderMap) -> PageResult {
    // A token for trying the HTTP API as the current user.
    let token = app.auth.issue(&mild_notify::inbox::Claims {
        user_id: me(&headers).id,
        organization_id: ORG,
        unit_id: UNIT,
        expires_at: Utc::now() + chrono::Duration::hours(12),
    });
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost:3000");
    let pool = app.live.pool.current();
    let providers = |c: Channel| pool.providers(c).join(", ");
    let page = json!({
        "email_providers": providers(Channel::Email),
        "whatsapp_providers": providers(Channel::WhatsApp),
        "inbox_providers": providers(Channel::Inbox),
        "database": display_path(&app.database_file),
        "outbox": display_path(&app.outbox_dir),
        "organization": ORG,
        "unit": UNIT,
        "token": token,
        "base_url": format!("http://{host}"),
    });
    render(&app, &headers, "home.html", "home", None, page).await
}

#[derive(Deserialize)]
struct SwitchUser {
    user: String,
    back: Option<String>,
}

async fn switch_user(Form(form): Form<SwitchUser>) -> PageResult {
    let u = user(&form.user).ok_or_else(|| not_found(format!("no user {:?}", form.user)))?;
    // Only back to one of our own pages.
    let back = form
        .back
        .filter(|b| b.starts_with('/') && !b.starts_with("//"))
        .unwrap_or_else(|| "/".into());
    let mut response = see_other(back);
    response.headers_mut().insert(
        header::SET_COOKIE,
        format!("{ME_COOKIE}={}; Path=/; SameSite=Lax; HttpOnly", u.key)
            .parse()
            .expect("valid cookie"),
    );
    Ok(response)
}

// ---- send ----------------------------------------------------------------------------

fn types_json() -> Value {
    NOTIFICATION_TYPES
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "urgent": t.urgent,
                "channels": t.channels.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                "variables": t.variables.iter().map(|v| json!({
                    "name": v.name,
                    "sample": v.sample,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

async fn send_page(State(app): AppState, headers: HeaderMap) -> PageResult {
    send_form(&app, &headers, None, StatusCode::OK).await
}

async fn send_form(
    app: &App,
    headers: &HeaderMap,
    error: Option<String>,
    status: StatusCode,
) -> PageResult {
    let page = json!({ "types": types_json(), "locales": LOCALES, "error": error });
    let mut response = render(app, headers, "send.html", "send", None, page).await?;
    *response.status_mut() = status;
    Ok(response)
}

/// The send form: `type`, `user`, `channel`, `locale`, optional `to`, and
/// one `var.<name>` per variable.
async fn send_message(
    State(app): AppState,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> PageResult {
    let field = |name: &str| {
        fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };
    let invalid = |message: String| {
        send_form(
            &app,
            &headers,
            Some(message),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
    };

    let Some(kind) = NotificationType::find(&field("type")) else {
        return invalid(format!("unknown notification type {:?}", field("type"))).await;
    };
    let Some(to_user) = user(&field("user")) else {
        return invalid("choose Ada or Bob".into()).await;
    };
    let Ok(channel) = field("channel").parse::<Channel>() else {
        return invalid(format!("unknown channel {:?}", field("channel"))).await;
    };
    let other_address = field("to");
    let recipient = match channel {
        Channel::Inbox => to_user.id.to_string(),
        _ if !other_address.is_empty() => other_address,
        Channel::Email => to_user.email.to_owned(),
        Channel::WhatsApp => to_user.phone.to_owned(),
    };
    let variables: Map<String, Value> = kind
        .variables
        .iter()
        .map(|v| (v.name.to_owned(), json!(field(&format!("var.{}", v.name)))))
        .collect();
    let notification = Notification::new(
        ORG,
        UNIT,
        channel,
        kind.name,
        recipient,
        format!("starter-{}", Uuid::now_v7()),
    )
    .user(to_user.id)
    .locale(field("locale"))
    .variables(Value::Object(variables));

    match mild_notify::send(&app.db, &app.cipher, notification).await {
        Ok(outcome) => {
            let notice = match outcome {
                SendOutcome::Enqueued(_) => "?notice=sent",
                SendOutcome::Duplicate(_) => "?notice=duplicate",
                // The trace says why.
                SendOutcome::Suppressed { .. } | SendOutcome::OptedOut { .. } => "",
            };
            Ok(see_other(format!("/log/{}{notice}", outcome.message_id())))
        }
        Err(mild_notify::Error::Invalid(message)) => invalid(message).await,
        Err(e) => Err(e.into()),
    }
}

// ---- inbox ---------------------------------------------------------------------------

async fn inbox_page(
    State(app): AppState,
    headers: HeaderMap,
    Query(q): Query<NoticeQuery>,
) -> PageResult {
    let me = me(&headers);
    let items = store::list(
        &app.db,
        &app.templates,
        &app.cipher,
        scope(me),
        &store::ListQuery {
            limit: Some(100),
            before: None,
            unread_only: false,
        },
    )
    .await?;
    let items: Vec<Value> = items
        .into_iter()
        .map(|mut item| {
            for key in ["created_at", "read_at"] {
                let shown = item[key]
                    .as_str()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| when(t.with_timezone(&Utc)));
                item[key] = json!(shown);
            }
            item
        })
        .collect();
    let page = json!({ "items": items });
    render(
        &app,
        &headers,
        "inbox.html",
        "inbox",
        q.notice.as_deref(),
        page,
    )
    .await
}

async fn inbox_read(State(app): AppState, headers: HeaderMap, Path(id): Path<Uuid>) -> PageResult {
    store::mark_read(&app.db, scope(me(&headers)), id, Utc::now())
        .await?
        .ok_or_else(|| not_found("no such inbox item for you"))?;
    Ok(see_other("/my/inbox?notice=read".into()))
}

async fn inbox_read_all(State(app): AppState, headers: HeaderMap) -> PageResult {
    store::mark_all_read(&app.db, scope(me(&headers)), Utc::now()).await?;
    Ok(see_other("/my/inbox?notice=all_read".into()))
}

// ---- delivery log --------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct LogQuery {
    recipient: Option<String>,
    channel: Option<String>,
    status: Option<String>,
    from: Option<String>,
    to: Option<String>,
    before: Option<String>,
}

const PAGE_SIZE: u64 = 50;

fn summary_json(m: &MessageSummary) -> Value {
    json!({
        "id": m.id,
        "type": m.kind,
        "channel": m.channel.as_str(),
        "recipient": m.recipient,
        "user": USERS.iter().find(|u| Some(u.id) == m.user_id).map(|u| u.name),
        "locale": m.locale,
        "status": trace::message_status_name(m.status),
        "final_status": m.final_status,
        "attempts": m.attempts,
        "created_at": when(m.created_at),
        "updated_at": when(m.updated_at),
        "body_deleted": m.body_deleted_at.map(when),
        "idempotency_key": m.idempotency_key,
    })
}

/// `2026-11-21` (start of that day, UTC) or an RFC 3339 time.
fn parse_day(s: &str, end_of_day: bool) -> Option<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    let day = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    let day = if end_of_day { day.succ_opt()? } else { day };
    Some(day.and_time(NaiveTime::MIN).and_utc())
}

async fn log_page(
    State(app): AppState,
    headers: HeaderMap,
    Query(q): Query<LogQuery>,
) -> PageResult {
    let given = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let mut problems = Vec::new();
    let channel = match given(&q.channel) {
        Some(c) => c
            .parse::<Channel>()
            .map_err(|_| problems.push(format!("unknown channel {c:?}")))
            .ok(),
        None => None,
    };
    let status = match given(&q.status).as_deref() {
        None => None,
        Some("pending") => Some(MessageStatus::Pending),
        Some("sent") => Some(MessageStatus::Sent),
        Some("failed") => Some(MessageStatus::Failed),
        Some("suppressed") => Some(MessageStatus::Suppressed),
        Some("opted_out") => Some(MessageStatus::OptedOut),
        Some(other) => {
            problems.push(format!("unknown status {other:?}"));
            None
        }
    };
    let mut day = |v: &Option<String>, end: bool, what: &str| match given(v) {
        Some(s) => parse_day(&s, end).or_else(|| {
            problems.push(format!(
                "{what}: expected a date like 2026-11-21, got {s:?}"
            ));
            None
        }),
        None => None,
    };
    let from = day(&q.from, false, "from");
    let to = day(&q.to, true, "to");
    let before = given(&q.before).and_then(|b| b.parse::<Uuid>().ok());

    let filter = MessageFilter {
        recipient: given(&q.recipient),
        channel,
        status,
        from,
        to,
        limit: Some(PAGE_SIZE),
        before,
        ..MessageFilter::default()
    };
    let messages = trace::find_messages(&app.db, &app.cipher, &filter).await?;
    // "Older" keeps the filters and continues after the last row.
    let older = (messages.len() as u64 == PAGE_SIZE).then(|| {
        let mut params: Vec<(&str, String)> = [
            ("recipient", given(&q.recipient)),
            ("channel", given(&q.channel)),
            ("status", given(&q.status)),
            ("from", given(&q.from)),
            ("to", given(&q.to)),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect();
        params.push((
            "before",
            messages
                .last()
                .map(|m| m.id.to_string())
                .unwrap_or_default(),
        ));
        let query: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{k}={}", urlencode(v)))
            .collect();
        format!("/log?{}", query.join("&"))
    });
    let page = json!({
        "messages": messages.iter().map(summary_json).collect::<Vec<_>>(),
        "filter": {
            "recipient": given(&q.recipient).unwrap_or_default(),
            "channel": given(&q.channel).unwrap_or_default(),
            "status": given(&q.status).unwrap_or_default(),
            "from": given(&q.from).unwrap_or_default(),
            "to": given(&q.to).unwrap_or_default(),
        },
        "channels": Channel::ALL.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        "statuses": ["pending", "sent", "failed", "suppressed", "opted_out"],
        "problems": problems,
        "older": older,
        "paged": before.is_some(),
    });
    render(&app, &headers, "log.html", "log", None, page).await
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn trace_page(
    State(app): AppState,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<NoticeQuery>,
) -> PageResult {
    let t = trace::trace(&app.db, id)
        .await?
        .ok_or_else(|| not_found(format!("no message {id}")))?;
    let replayable = matches!(
        t.message.status,
        MessageStatus::Failed | MessageStatus::Suppressed | MessageStatus::OptedOut
    ) && t.message.body_deleted_at.is_none();
    // Still on its way and due within seconds: refresh until it is done.
    let refresh = t.message.status == MessageStatus::Pending
        && t.next_attempt_at
            .is_none_or(|at| at <= Utc::now() + chrono::Duration::seconds(5));
    let attempts: Vec<Value> = t
        .attempts
        .iter()
        .map(|a| {
            // The file provider's id is the file it wrote.
            let file = (a.provider == "file")
                .then(|| a.provider_message_id.clone())
                .flatten()
                .filter(|name| valid_outbox_name(name));
            json!({
                "attempt": a.attempt,
                "provider": a.provider,
                "status": trace::status_name(a.status),
                "provider_message_id": a.provider_message_id,
                "file": file,
                "response": a.response,
                "error": a.error,
                "at": when(a.at),
            })
        })
        .collect();
    let page = json!({
        "message": summary_json(&t.message),
        "attempts": attempts,
        "timeline": t.timeline.iter().map(|e| json!({ "at": when(e.at), "event": e.event })).collect::<Vec<_>>(),
        "next_attempt_at": t.next_attempt_at.map(when),
        "replayable": replayable,
        "refresh": refresh,
    });
    // Right after sending or replaying: say what happens next.
    let notice = match q.notice.as_deref() {
        Some("sent" | "replayed") if t.message.status == MessageStatus::Pending => {
            Some(if refresh { "queued" } else { "waiting" })
        }
        other => other,
    };
    render(&app, &headers, "trace.html", "log", notice, page).await
}

async fn replay_message(State(app): AppState, Path(id): Path<Uuid>) -> PageResult {
    let notice = match mild_notify::replay(&app.db, id).await {
        Ok(ReplayOutcome::Enqueued) => "replayed",
        Ok(ReplayOutcome::Suppressed { .. }) => "replay_suppressed",
        Ok(ReplayOutcome::OptedOut { .. }) => "replay_opted_out",
        Err(ReplayError::NotFound(_)) => return Err(not_found(format!("no message {id}"))),
        Err(ReplayError::NotReplayable { .. }) => "not_replayable",
        Err(ReplayError::BodyDeleted(_)) => "body_deleted",
        Err(e) => return Err(e.into()),
    };
    Ok(see_other(format!("/log/{id}?notice={notice}")))
}

// ---- preferences ---------------------------------------------------------------------

async fn preferences_page(
    State(app): AppState,
    headers: HeaderMap,
    Query(q): Query<NoticeQuery>,
) -> PageResult {
    preferences_view(&app, &headers, q.notice.as_deref(), None, StatusCode::OK).await
}

async fn preferences_view(
    app: &App,
    headers: &HeaderMap,
    notice: Option<&str>,
    error: Option<String>,
    status: StatusCode,
) -> PageResult {
    let me = me(headers);
    let mut rows = Vec::new();
    for t in NOTIFICATION_TYPES {
        let mut cells = Vec::new();
        for c in Channel::ALL {
            let cell = if t.supports(c) {
                let off = preferences::opted_out(&app.db, me.id, c, t.name).await?;
                json!({ "channel": c.as_str(), "supported": true, "on": off.is_none() })
            } else {
                json!({ "channel": c.as_str(), "supported": false, "on": false })
            };
            cells.push(cell);
        }
        rows.push(json!({ "type": t.name, "urgent": t.urgent, "cells": cells }));
    }
    // Set through the API for a whole channel; the page sets types one by one.
    let whole_channel_off: Vec<&str> = preferences::list(&app.db, me.id)
        .await?
        .iter()
        .filter(|p| p.kind == preferences::ALL_TYPES && !p.enabled)
        .map(|p| p.channel.as_str())
        .collect();
    let quiet = preferences::quiet_hours(&app.db, me.id).await?;
    let quiet_json = quiet.as_ref().map(|q| {
        json!({
            "time_zone": q.time_zone,
            "starts_at": q.starts_at.format("%H:%M").to_string(),
            "ends_at": q.ends_at.format("%H:%M").to_string(),
            "quiet_now_until": preferences::quiet_until(q, Utc::now()).map(when),
        })
    });
    let page = json!({
        "channels": Channel::ALL.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        "rows": rows,
        "whole_channel_off": whole_channel_off,
        "quiet": quiet_json,
        "error": error,
    });
    let mut response = render(
        app,
        headers,
        "preferences.html",
        "preferences",
        notice,
        page,
    )
    .await?;
    *response.status_mut() = status;
    Ok(response)
}

/// Checkboxes named `<type>.<channel>`; an unchecked box is not sent.
async fn save_preferences(
    State(app): AppState,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> PageResult {
    let me = me(&headers);
    for t in NOTIFICATION_TYPES {
        for c in t.channels {
            let name = format!("{}.{}", t.name, c.as_str());
            let on = fields.iter().any(|(k, _)| *k == name);
            preferences::set(&app.db, me.id, *c, t.name, on).await??;
        }
    }
    Ok(see_other("/my/preferences?notice=prefs_saved".into()))
}

#[derive(Deserialize)]
struct QuietForm {
    action: String,
    #[serde(default)]
    time_zone: String,
    #[serde(default)]
    starts_at: String,
    #[serde(default)]
    ends_at: String,
}

async fn save_quiet_hours(
    State(app): AppState,
    headers: HeaderMap,
    Form(form): Form<QuietForm>,
) -> PageResult {
    let me = me(&headers);
    if form.action == "clear" {
        preferences::clear_quiet_hours(&app.db, me.id).await?;
        return Ok(see_other("/my/preferences?notice=quiet_cleared".into()));
    }
    let time = |s: &str| NaiveTime::parse_from_str(s.trim(), "%H:%M");
    let (Ok(starts), Ok(ends)) = (time(&form.starts_at), time(&form.ends_at)) else {
        let error = "times look like 22:00".to_owned();
        return preferences_view(
            &app,
            &headers,
            None,
            Some(error),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    };
    match preferences::set_quiet_hours(&app.db, me.id, form.time_zone.trim(), starts, ends).await? {
        Ok(()) => Ok(see_other("/my/preferences?notice=quiet_saved".into())),
        Err(e) => {
            preferences_view(
                &app,
                &headers,
                None,
                Some(e.to_string()),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
    }
}

// ---- outbox folder -------------------------------------------------------------------

/// `<uuid>.eml` or `<uuid>.whatsapp.json`: the only files the pages show.
fn valid_outbox_name(name: &str) -> bool {
    let id = name
        .strip_suffix(".eml")
        .or_else(|| name.strip_suffix(".whatsapp.json"));
    id.is_some_and(|id| Uuid::parse_str(id).is_ok())
}

async fn outbox_page(State(app): AppState, headers: HeaderMap) -> PageResult {
    let mut files = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(&app.outbox_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_outbox_name(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let modified: DateTime<Utc> = meta.modified().map(Into::into).unwrap_or_default();
            files.push((modified, name, meta.len()));
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let files: Vec<Value> = files
        .iter()
        .take(200)
        .map(|(modified, name, size)| {
            json!({
                "name": name,
                "message_id": name.split('.').next(),
                "kind": if name.ends_with(".eml") { "email" } else { "whatsapp" },
                "size": size,
                "modified": when(*modified),
            })
        })
        .collect();
    let page = json!({ "files": files, "dir": display_path(&app.outbox_dir) });
    render(&app, &headers, "outbox.html", "outbox", None, page).await
}

async fn outbox_file(
    State(app): AppState,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> PageResult {
    if !valid_outbox_name(&name) {
        return Err(not_found("no such file"));
    }
    let bytes = tokio::fs::read(app.outbox_dir.join(&name))
        .await
        .map_err(|_| not_found("no such file"))?;
    let page = json!({
        "name": name,
        "message_id": name.split('.').next(),
        "contents": String::from_utf8_lossy(&bytes),
    });
    render(&app, &headers, "outbox_file.html", "outbox", None, page).await
}
