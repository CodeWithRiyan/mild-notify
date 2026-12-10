//! Which browser origins may call the inbox API (CORS).
//!
//! The list lives in `notify_cors_origins`, shared by every instance and
//! managed with `mild-notify cors add|remove|list`. Each instance keeps a
//! copy in memory, reloaded every [`REFRESH`] and, on PostgreSQL, right away
//! when the list changes (`NOTIFY` on [`CONFIG_CHANNEL`]).
//!
//! Only the inbox routes get CORS headers; webhooks are called by servers.
//! Requests carry the token in `Authorization` (no cookies), so credentials
//! are not allowed.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::http::{HeaderName, HeaderValue, Method, header};
use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QueryTrait, Statement,
};
use tower_http::cors::{AllowOrigin, CorsLayer};
use uuid::Uuid;

use crate::entity::cors_origin;

pub use crate::entity::cors_origin::Model as CorsOrigin;

/// How often every instance reloads the list anyway.
pub const REFRESH: Duration = Duration::from_secs(30);
/// PostgreSQL channel announcing configuration changes.
pub const CONFIG_CHANNEL: &str = "mild_notify_config";

/// `https://App.Example.com:443/` -> `https://app.example.com`, as browsers
/// send it in the `Origin` header. `None` unless it is an http(s) origin
/// without path, query or credentials.
pub fn normalize(origin: &str) -> Option<String> {
    let url = reqwest::Url::parse(origin.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return None;
    }
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// The allowed origins, as this instance currently knows them.
#[derive(Debug, Default)]
pub struct CorsOrigins {
    origins: RwLock<HashSet<String>>,
}

impl CorsOrigins {
    /// Loads the allowed origins from the database.
    pub async fn load(db: &impl ConnectionTrait) -> Result<Arc<Self>, DbErr> {
        let me = Arc::new(Self::default());
        me.refresh(db).await?;
        Ok(me)
    }

    /// Reloads the list from the database.
    pub async fn refresh(&self, db: &impl ConnectionTrait) -> Result<(), DbErr> {
        let set: HashSet<String> = list(db).await?.into_iter().map(|o| o.origin).collect();
        *self.origins.write().unwrap() = set;
        Ok(())
    }

    /// Whether `origin` (as the browser sends it) is allowed.
    pub fn allows(&self, origin: &str) -> bool {
        self.origins.read().unwrap().contains(origin)
    }

    /// The CORS layer for the inbox routes.
    pub fn layer(self: &Arc<Self>) -> CorsLayer {
        let origins = self.clone();
        CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(move |origin: &HeaderValue, _| {
                origin.to_str().is_ok_and(|o| origins.allows(o))
            }))
            .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                HeaderName::from_static("last-event-id"),
            ])
            .max_age(Duration::from_secs(600))
    }
}

/// An origin that is not an http(s) origin without path, query or credentials.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not an origin like https://app.example.com")]
pub struct InvalidOrigin(pub String);

/// Tells every instance to reload now (PostgreSQL; SQLite has one instance).
async fn announce(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    if db.get_database_backend() == DatabaseBackend::Postgres {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            // The payload names the schema, so only this deployment reloads.
            "SELECT pg_notify($1, current_schema())",
            [CONFIG_CHANNEL.into()],
        ))
        .await?;
    }
    Ok(())
}

/// Allows `origin`; returns whether it was added now.
pub async fn add(
    db: &impl ConnectionTrait,
    origin: &str,
    organization_id: Option<Uuid>,
    note: Option<&str>,
) -> Result<Result<bool, InvalidOrigin>, DbErr> {
    let Some(origin) = normalize(origin) else {
        return Ok(Err(InvalidOrigin(origin.to_owned())));
    };
    let insert = cors_origin::Entity::insert(cors_origin::ActiveModel {
        id: Set(Uuid::now_v7()),
        origin: Set(origin),
        organization_id: Set(organization_id),
        note: Set(note.map(str::to_owned)),
        created_at: Set(crate::db_time(Utc::now())),
    })
    .on_conflict(
        OnConflict::column(cors_origin::Column::Origin)
            .do_nothing()
            .to_owned(),
    )
    .build(db.get_database_backend());
    let added = db.execute(insert).await?.rows_affected() == 1;
    announce(db).await?;
    Ok(Ok(added))
}

/// Disallows `origin`; returns whether it was allowed.
pub async fn remove(db: &impl ConnectionTrait, origin: &str) -> Result<bool, DbErr> {
    let Some(origin) = normalize(origin) else {
        return Ok(false);
    };
    let removed = cors_origin::Entity::delete_many()
        .filter(cors_origin::Column::Origin.eq(origin))
        .exec(db)
        .await?
        .rows_affected
        > 0;
    announce(db).await?;
    Ok(removed)
}

/// Every allowed origin, sorted.
pub async fn list(db: &impl ConnectionTrait) -> Result<Vec<CorsOrigin>, DbErr> {
    cors_origin::Entity::find()
        .order_by_asc(cors_origin::Column::Origin)
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn origins_are_normalized_like_browsers_send_them() {
        assert_eq!(
            normalize("https://App.Example.com/").as_deref(),
            Some("https://app.example.com")
        );
        assert_eq!(
            normalize("https://app.example.com:443").as_deref(),
            Some("https://app.example.com")
        );
        assert_eq!(
            normalize("http://localhost:5173").as_deref(),
            Some("http://localhost:5173")
        );
        for bad in [
            "app.example.com",
            "ftp://x.example",
            "https://x.example/path",
            "https://u:p@x.example",
            "*",
        ] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
    }
}
