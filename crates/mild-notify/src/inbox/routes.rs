//! The inbox HTTP API and live event stream.
//!
//! | route | |
//! |---|---|
//! | `GET /inbox?limit=&before=&unread=true` | items, newest first: `{ "items": [...], "next_before": <id> }` |
//! | `GET /inbox/unread-count` | `{ "unread": n }` |
//! | `POST /inbox/{id}/read` | `{ "id", "read_at" }`, or 404 |
//! | `POST /inbox/read-all` | `{ "marked": n }` |
//! | `GET /inbox/stream` | server-sent events (see below) |
//! | `GET /preferences` | the caller's preferences and quiet hours |
//! | `PUT /preferences` | `{ "channel", "type" (or "*"), "enabled" }` |
//! | `PUT /preferences/quiet-hours` | `{ "time_zone", "starts_at": "22:00", "ends_at": "07:00" }` |
//! | `DELETE /preferences/quiet-hours` | no quiet hours |
//!
//! Every route needs the caller's token (see [`super::auth`]) and only ever
//! touches items of the caller's user, organization and unit.
//!
//! Stream events: `message` (a new item, same JSON as the list, `id` = item
//! id), `unread` (`{ "count": n }`, on connect and whenever it changes),
//! `resync` (events were dropped; refetch the list). On reconnect, the
//! browser's `Last-Event-ID` header replays the items it missed. The stream
//! ends when the token expires, so the page should reconnect with a fresh one.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::{StreamExt, stream};
use sea_orm::DatabaseConnection;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use super::store::{self, ListQuery};
use super::{Claims, InboxAuth, InboxEvent, InboxHub, Scope};
use crate::crypto::BodyCipher;
use crate::templates::Templates;

/// What the inbox routes need.
#[derive(Clone)]
pub struct InboxState {
    /// The database.
    pub db: DatabaseConnection,
    /// For rendering items.
    pub templates: Arc<Templates>,
    /// For opening message bodies.
    pub cipher: Arc<BodyCipher>,
    /// Live events; the same hub the inbox provider publishes to.
    pub hub: Arc<InboxHub>,
    /// Checks tokens.
    pub auth: Arc<InboxAuth>,
}

/// The inbox and preferences routes (see the module docs). Add CORS yourself if browsers on other origins call them (the service uses [`crate::cors::CorsOrigins::layer`]).
pub fn router(state: InboxState) -> Router {
    Router::new()
        .route("/inbox", get(list))
        .route("/inbox/unread-count", get(unread_count))
        .route("/inbox/read-all", post(read_all))
        .route("/inbox/{id}/read", post(read_one))
        .route("/inbox/stream", get(stream))
        .route("/preferences", get(get_preferences).put(put_preference))
        .route(
            "/preferences/quiet-hours",
            axum::routing::put(put_quiet_hours).delete(delete_quiet_hours),
        )
        .with_state(state)
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn db_error(e: sea_orm::DbErr) -> Response {
    tracing::error!(error = %e, "inbox query failed");
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// `Authorization: Bearer <token>`, or `?access_token=` (for EventSource).
/// The error is the message for the 401 response.
fn authenticate(
    state: &InboxState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<Claims, String> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let token = bearer
        .or(query.get("access_token").map(String::as_str))
        .ok_or_else(|| "missing access token".to_owned())?;
    state
        .auth
        .verify(token, Utc::now())
        .map_err(|e| e.to_string())
}

async fn list(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    let limit = match q.get("limit").map(|l| l.parse::<u64>()) {
        None => None,
        Some(Ok(l)) => Some(l),
        Some(Err(_)) => return error(StatusCode::BAD_REQUEST, "limit must be a number"),
    };
    let before = match q.get("before").map(|b| Uuid::parse_str(b)) {
        None => None,
        Some(Ok(b)) => Some(b),
        Some(Err(_)) => return error(StatusCode::BAD_REQUEST, "before must be an item id"),
    };
    let query = ListQuery {
        limit,
        before,
        unread_only: matches!(q.get("unread").map(String::as_str), Some("true" | "1")),
    };
    match store::list(&st.db, &st.templates, &st.cipher, claims.into(), &query).await {
        Ok(items) => {
            let next = items.last().map(|i| i["id"].clone()).unwrap_or(Value::Null);
            Json(json!({ "items": items, "next_before": next })).into_response()
        }
        Err(e) => db_error(e),
    }
}

async fn unread_count(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    match store::unread_count(&st.db, claims.into()).await {
        Ok(n) => Json(json!({ "unread": n })).into_response(),
        Err(e) => db_error(e),
    }
}

async fn read_one(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    // Someone else's id and a malformed id look the same: not found.
    let Ok(id) = Uuid::parse_str(&id) else {
        return error(StatusCode::NOT_FOUND, "no such inbox item");
    };
    let scope = Scope::from(claims);
    match store::mark_read(&st.db, scope, id, crate::db_time(Utc::now())).await {
        Ok(Some(read_at)) => {
            st.hub.publish(InboxEvent::Read { scope }).await;
            Json(json!({ "id": id, "read_at": read_at.to_rfc3339() })).into_response()
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "no such inbox item"),
        Err(e) => db_error(e),
    }
}

async fn read_all(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    let scope = Scope::from(claims);
    match store::mark_all_read(&st.db, scope, crate::db_time(Utc::now())).await {
        Ok(n) => {
            if n > 0 {
                st.hub.publish(InboxEvent::Read { scope }).await;
            }
            Json(json!({ "marked": n })).into_response()
        }
        Err(e) => db_error(e),
    }
}

fn message_event(item: &Value) -> Event {
    Event::default()
        .event("message")
        .id(item["id"].as_str().unwrap_or_default())
        .data(item.to_string())
}

async fn unread_event(st: &InboxState, scope: Scope) -> Option<Event> {
    match store::unread_count(&st.db, scope).await {
        Ok(n) => Some(
            Event::default()
                .event("unread")
                .data(json!({ "count": n }).to_string()),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "cannot count unread inbox items");
            None
        }
    }
}

async fn stream(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    let scope = Scope::from(claims);
    // Subscribe before reading the database, so nothing falls in between.
    let events = st.hub.subscribe();

    let mut first = Vec::new();
    let last_seen = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Uuid::parse_str(v).ok());
    if let Some(after) = last_seen {
        match store::since(&st.db, &st.templates, &st.cipher, scope, after).await {
            Ok(items) => first.extend(items.iter().map(message_event)),
            Err(e) => return db_error(e),
        }
    }
    first.extend(unread_event(&st, scope).await);

    let live = stream::unfold((events, st.clone()), move |(mut events, st)| async move {
        loop {
            let batch = match events.recv().await {
                Ok(InboxEvent::Resync) => vec![Event::default().event("resync").data("{}")],
                Ok(ev) if ev.scope() != Some(scope) => continue,
                Ok(InboxEvent::New { item, .. }) => {
                    let mut batch = vec![message_event(&item)];
                    batch.extend(unread_event(&st, scope).await);
                    batch
                }
                Ok(InboxEvent::Read { .. }) => unread_event(&st, scope).await.into_iter().collect(),
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "inbox stream fell behind");
                    vec![Event::default().event("resync").data("{}")]
                }
                Err(RecvError::Closed) => return None,
            };
            return Some((batch, (events, st)));
        }
    })
    .flat_map(stream::iter);

    let mut closed = st.hub.closed();
    let token_left = (claims.expires_at - Utc::now())
        .to_std()
        .unwrap_or(Duration::ZERO);
    let end = async move {
        tokio::select! {
            _ = closed.wait_for(|c| *c) => {}
            _ = tokio::time::sleep(token_left) => {}
        }
    };
    let body = stream::iter(first)
        .chain(live)
        .map(Ok::<_, Infallible>)
        .take_until(end);
    Sse::new(body)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

// ---- preferences ---------------------------------------------------------------------

async fn preferences_json(st: &InboxState, user: Uuid) -> Result<Value, sea_orm::DbErr> {
    let prefs = crate::preferences::list(&st.db, user).await?;
    let quiet = crate::preferences::quiet_hours(&st.db, user).await?;
    Ok(json!({
        "preferences": prefs
            .iter()
            .map(|p| json!({ "channel": p.channel.as_str(), "type": p.kind, "enabled": p.enabled }))
            .collect::<Vec<_>>(),
        "quiet_hours": quiet.map(|q| json!({
            "time_zone": q.time_zone,
            "starts_at": q.starts_at.format("%H:%M").to_string(),
            "ends_at": q.ends_at.format("%H:%M").to_string(),
        })),
    }))
}

async fn get_preferences(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    match preferences_json(&st, claims.user_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e),
    }
}

async fn put_preference(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::BAD_REQUEST, "expected JSON");
    };
    let channel = match v["channel"]
        .as_str()
        .map(str::parse::<crate::entity::Channel>)
    {
        Some(Ok(c)) => c,
        Some(Err(e)) => return error(StatusCode::BAD_REQUEST, e),
        None => return error(StatusCode::BAD_REQUEST, "missing channel"),
    };
    let (Some(kind), Some(enabled)) = (v["type"].as_str(), v["enabled"].as_bool()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "expected { channel, type, enabled }",
        );
    };
    match crate::preferences::set(&st.db, claims.user_id, channel, kind, enabled).await {
        Ok(Ok(())) => match preferences_json(&st, claims.user_id).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => db_error(e),
        },
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => db_error(e),
    }
}

async fn put_quiet_hours(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::BAD_REQUEST, "expected JSON");
    };
    let time = |k: &str| {
        v[k].as_str()
            .and_then(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok())
    };
    let (Some(tz), Some(starts), Some(ends)) =
        (v["time_zone"].as_str(), time("starts_at"), time("ends_at"))
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "expected { time_zone, starts_at: \"HH:MM\", ends_at: \"HH:MM\" }",
        );
    };
    match crate::preferences::set_quiet_hours(&st.db, claims.user_id, tz, starts, ends).await {
        Ok(Ok(())) => match preferences_json(&st, claims.user_id).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => db_error(e),
        },
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => db_error(e),
    }
}

async fn delete_quiet_hours(
    State(st): State<InboxState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let claims = match authenticate(&st, &headers, &q) {
        Ok(c) => c,
        Err(msg) => return error(StatusCode::UNAUTHORIZED, msg),
    };
    match crate::preferences::clear_quiet_hours(&st.db, claims.user_id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error(e),
    }
}
