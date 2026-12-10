//! Inbox queries. Every one is limited to the caller's user, organization and
//! unit: the organization and unit are checked on the message itself.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::Scope;
use crate::crypto::{self, BodyCipher};
use crate::entity::{Channel, inbox, message};
use crate::templates::Templates;

/// Most items one list request returns.
pub const MAX_LIMIT: u64 = 200;

/// `notify_messages.id` of the caller's organization and unit.
fn scoped_messages(scope: Scope) -> sea_orm::sea_query::SelectStatement {
    Query::select()
        .column(message::Column::Id)
        .from(message::Entity)
        .and_where(Expr::col(message::Column::OrganizationId).eq(scope.organization_id))
        .and_where(Expr::col(message::Column::UnitId).eq(scope.unit_id))
        .to_owned()
}

fn scoped(scope: Scope) -> sea_orm::Select<inbox::Entity> {
    inbox::Entity::find()
        .filter(inbox::Column::UserId.eq(scope.user_id))
        .filter(inbox::Column::MessageId.in_subquery(scoped_messages(scope)))
}

/// The JSON for one inbox item, as listed and as pushed on the stream.
/// `variables` is the decrypted body; `None` once retention deleted it.
pub fn item_json(
    row: &inbox::Model,
    msg: &message::Model,
    variables: Option<&Value>,
    title: &str,
    body: &str,
) -> Value {
    json!({
        "id": row.id,
        "message_id": msg.id,
        "type": msg.kind,
        "title": title,
        "body": body,
        "variables": variables,
        "body_deleted": msg.body_deleted_at.is_some(),
        "locale": msg.locale,
        "created_at": row.created_at.to_rfc3339(),
        "read_at": row.read_at.map(|t| t.to_rfc3339()),
    })
}

/// Renders the inbox template for a stored message. A message whose body was
/// deleted by retention, or whose type was removed, still lists, titled by
/// its type.
fn render(
    templates: &Templates,
    cipher: &BodyCipher,
    row: &inbox::Model,
    msg: &message::Model,
) -> Value {
    let variables = match crypto::body(cipher, msg) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(message_id = %msg.id, error = %e, "cannot decrypt inbox item");
            None
        }
    };
    let Some(variables) = variables else {
        return item_json(row, msg, None, &msg.kind, "");
    };
    match templates.render(&msg.kind, Channel::Inbox, &msg.locale, &variables) {
        Ok(r) => item_json(
            row,
            msg,
            Some(&variables),
            r.subject.as_deref().unwrap_or(&msg.kind),
            &r.body,
        ),
        Err(e) => {
            tracing::warn!(message_id = %msg.id, error = %e, "cannot render inbox item");
            item_json(row, msg, Some(&variables), &msg.kind, "")
        }
    }
}

/// Paging and filtering for [`list`].
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    /// At most this many items (default 50, at most [`MAX_LIMIT`]).
    pub limit: Option<u64>,
    /// Items older than this item id (paging: pass the last id you got).
    pub before: Option<Uuid>,
    /// Only unread items.
    pub unread_only: bool,
}

/// Newest first.
pub async fn list(
    db: &DatabaseConnection,
    templates: &Templates,
    cipher: &BodyCipher,
    scope: Scope,
    q: &ListQuery,
) -> Result<Vec<Value>, DbErr> {
    let mut select = scoped(scope);
    if let Some(before) = q.before {
        select = select.filter(inbox::Column::Id.lt(before));
    }
    if q.unread_only {
        select = select.filter(inbox::Column::ReadAt.is_null());
    }
    let rows = select
        .find_also_related(message::Entity)
        .order_by_desc(inbox::Column::Id)
        .limit(q.limit.unwrap_or(50).clamp(1, MAX_LIMIT))
        .all(db)
        .await?;
    Ok(rows
        .iter()
        .filter_map(|(row, msg)| msg.as_ref().map(|m| render(templates, cipher, row, m)))
        .collect())
}

/// Items that arrived after `after`, oldest first (resuming a stream).
pub async fn since(
    db: &DatabaseConnection,
    templates: &Templates,
    cipher: &BodyCipher,
    scope: Scope,
    after: Uuid,
) -> Result<Vec<Value>, DbErr> {
    let rows = scoped(scope)
        .filter(inbox::Column::Id.gt(after))
        .find_also_related(message::Entity)
        .order_by_asc(inbox::Column::Id)
        .limit(MAX_LIMIT)
        .all(db)
        .await?;
    Ok(rows
        .iter()
        .filter_map(|(row, msg)| msg.as_ref().map(|m| render(templates, cipher, row, m)))
        .collect())
}

/// How many of the caller's items are unread.
pub async fn unread_count(db: &DatabaseConnection, scope: Scope) -> Result<u64, DbErr> {
    scoped(scope)
        .filter(inbox::Column::ReadAt.is_null())
        .count(db)
        .await
}

/// Marks one item read. `None` if the caller has no such item; an item
/// already read keeps its first `read_at`.
pub async fn mark_read(
    db: &DatabaseConnection,
    scope: Scope,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, DbErr> {
    inbox::Entity::update_many()
        .col_expr(inbox::Column::ReadAt, Expr::value(now))
        .filter(inbox::Column::Id.eq(id))
        .filter(inbox::Column::UserId.eq(scope.user_id))
        .filter(inbox::Column::ReadAt.is_null())
        .filter(inbox::Column::MessageId.in_subquery(scoped_messages(scope)))
        .exec(db)
        .await?;
    Ok(scoped(scope)
        .filter(inbox::Column::Id.eq(id))
        .one(db)
        .await?
        .and_then(|row| row.read_at))
}

/// Marks every unread item read; returns how many.
pub async fn mark_all_read(
    db: &DatabaseConnection,
    scope: Scope,
    now: DateTime<Utc>,
) -> Result<u64, DbErr> {
    Ok(inbox::Entity::update_many()
        .col_expr(inbox::Column::ReadAt, Expr::value(now))
        .filter(inbox::Column::UserId.eq(scope.user_id))
        .filter(inbox::Column::ReadAt.is_null())
        .filter(inbox::Column::MessageId.in_subquery(scoped_messages(scope)))
        .exec(db)
        .await?
        .rows_affected)
}

/// One item by id, with the scope it belongs to (for live events).
pub async fn item(
    db: &DatabaseConnection,
    templates: &Templates,
    cipher: &BodyCipher,
    id: Uuid,
) -> Result<Option<(Scope, Value)>, DbErr> {
    let found = inbox::Entity::find_by_id(id)
        .find_also_related(message::Entity)
        .one(db)
        .await?;
    Ok(found.and_then(|(row, msg)| {
        let msg = msg?;
        let scope = Scope {
            user_id: row.user_id,
            organization_id: msg.organization_id,
            unit_id: msg.unit_id,
        };
        Some((scope, render(templates, cipher, &row, &msg)))
    }))
}

/// The ids a caller sees, for tests and tools.
pub async fn ids(db: &DatabaseConnection, scope: Scope) -> Result<Vec<Uuid>, DbErr> {
    scoped(scope)
        .select_only()
        .column(inbox::Column::Id)
        .order_by_desc(inbox::Column::Id)
        .into_tuple()
        .all(db)
        .await
}
