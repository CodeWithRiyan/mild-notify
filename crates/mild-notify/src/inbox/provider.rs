//! Delivers `inbox` messages: writes the `notify_inbox` row and pushes the
//! item to the user's open event streams.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QueryTrait,
};
use uuid::Uuid;

use super::{InboxEvent, InboxHub, Scope, store};
use crate::entity::{Channel, MessageStatus, inbox, message};
use crate::provider::{Delivered, OutgoingMessage, Provider, ProviderError};

/// Delivers inbox messages: stores the item and publishes it to the user's open streams through `hub`.
pub struct InboxProvider {
    db: DatabaseConnection,
    hub: Arc<InboxHub>,
}

impl InboxProvider {
    /// A provider writing to `db`; give it the hub your inbox routes use.
    pub fn new(db: DatabaseConnection, hub: Arc<InboxHub>) -> Self {
        Self { db, hub }
    }
}

fn db_err(e: sea_orm::DbErr) -> ProviderError {
    ProviderError::transient(format!("inbox: {e}"))
}

#[async_trait]
impl Provider for InboxProvider {
    fn name(&self) -> &str {
        "inbox"
    }

    fn supports(&self, channel: Channel) -> bool {
        channel == Channel::Inbox
    }

    async fn deliver(&self, m: &OutgoingMessage) -> Result<Delivered, ProviderError> {
        let user_id = Uuid::parse_str(m.recipient.trim()).map_err(|_| {
            ProviderError::permanent(format!(
                "inbox recipient {:?} is not a user id",
                m.recipient
            ))
        })?;
        let row = inbox::Model {
            id: Uuid::now_v7(),
            user_id,
            message_id: m.id,
            read_at: None,
            created_at: crate::db_time(Utc::now()),
        };
        // A retry after a lost result finds the row already there.
        let insert = inbox::Entity::insert(inbox::ActiveModel {
            id: Set(row.id),
            user_id: Set(row.user_id),
            message_id: Set(row.message_id),
            read_at: Set(None),
            created_at: Set(row.created_at),
        })
        .on_conflict(
            OnConflict::columns([inbox::Column::UserId, inbox::Column::MessageId])
                .do_nothing()
                .to_owned(),
        )
        .build(self.db.get_database_backend());
        let inserted = self
            .db
            .execute(insert)
            .await
            .map_err(db_err)?
            .rows_affected()
            == 1;
        if !inserted {
            let existing = inbox::Entity::find()
                .filter(inbox::Column::UserId.eq(user_id))
                .filter(inbox::Column::MessageId.eq(m.id))
                .one(&self.db)
                .await
                .map_err(db_err)?
                .ok_or_else(|| ProviderError::transient("inbox row vanished"))?;
            return Ok(Delivered {
                provider_message_id: Some(existing.id.to_string()),
                response: Some(format!("already in the inbox as {}", existing.id)),
            });
        }

        let msg = message::Model {
            id: m.id,
            organization_id: m.organization_id,
            unit_id: m.unit_id,
            idempotency_key: m.idempotency_key.clone(),
            kind: m.kind.clone(),
            recipient: m.recipient.clone(),
            channel: m.channel,
            locale: m.locale.clone(),
            variables: None,
            status: MessageStatus::Pending,
            created_at: m.created_at,
            updated_at: m.created_at,
            user_id: Some(user_id),
            body: None,
            body_deleted_at: None,
            recipient_hash: None,
        };
        let title = m.rendered.subject.as_deref().unwrap_or(&m.kind);
        self.hub
            .publish(InboxEvent::New {
                scope: Scope {
                    user_id,
                    organization_id: m.organization_id,
                    unit_id: m.unit_id,
                },
                item: store::item_json(&row, &msg, Some(&m.variables), title, &m.rendered.body),
            })
            .await;
        Ok(Delivered {
            provider_message_id: Some(row.id.to_string()),
            response: Some(format!("added to the inbox as {}", row.id)),
        })
    }
}
