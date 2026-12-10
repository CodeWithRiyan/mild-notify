//! Provider status reports (webhooks) applied to `notify_deliveries`.
//!
//! A report moves its delivery (found by provider and provider message id)
//! forward, never backwards: see [`DeliveryStatus::rank`]. The update is a
//! single conditional `UPDATE`, so concurrent or repeated webhooks cannot
//! move a delivery back either. A `failed` report also marks the message
//! `failed`, in the same transaction.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, Func};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter,
    TransactionTrait,
};
use uuid::Uuid;

use crate::entity::{DeliveryStatus, MessageStatus, delivery, message};

/// One status a provider reported for one delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// `notify_deliveries.provider`, e.g. `whatsapp`, `resend`.
    pub provider: &'static str,
    /// The provider's id for the message (WhatsApp `wamid`, Resend `email_id`).
    pub provider_message_id: String,
    /// The reported status.
    pub status: DeliveryStatus,
    /// When the provider says it happened.
    pub at: DateTime<Utc>,
    /// For `failed`: what the provider said.
    pub error: Option<String>,
    /// Our message id, when the provider echoes it back (WhatsApp
    /// `biz_opaque_callback_data`, Resend tags).
    pub message_id: Option<Uuid>,
}

/// What [`apply_status_reports`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Deliveries moved forward.
    pub updated: usize,
    /// Already at this status or further (repeats, out-of-order reports).
    pub unchanged: usize,
    /// No delivery has this provider id yet, but its message is still being
    /// sent: the report arrived before the worker committed. Ask the provider
    /// to retry.
    pub not_yet_recorded: usize,
    /// No such delivery, and none expected (another system's message).
    pub unknown: usize,
    /// Entries that were not tracked status reports.
    pub ignored: usize,
}

/// Writes status reports into `notify_deliveries`, only ever moving forward.
pub async fn apply_status_reports(
    db: &DatabaseConnection,
    reports: &[StatusReport],
) -> Result<ApplyOutcome, DbErr> {
    let mut outcome = ApplyOutcome::default();
    for r in reports {
        let txn = db.begin().await?;
        let earlier = r.status.predecessors();
        let moved = if earlier.is_empty() {
            false
        } else {
            let mut update = delivery::Entity::update_many()
                .col_expr(delivery::Column::Status, Expr::value(r.status))
                .filter(delivery::Column::Provider.eq(r.provider))
                .filter(delivery::Column::ProviderMessageId.eq(&r.provider_message_id))
                .filter(delivery::Column::Status.is_in(earlier));
            match r.status {
                DeliveryStatus::Delivered => {
                    update = update.col_expr(delivery::Column::DeliveredAt, Expr::value(r.at));
                }
                DeliveryStatus::Read => {
                    // Read implies delivered, even if that report is late or lost.
                    update = update
                        .col_expr(delivery::Column::ReadAt, Expr::value(r.at))
                        .col_expr(
                            delivery::Column::DeliveredAt,
                            Func::coalesce([
                                Expr::col(delivery::Column::DeliveredAt).into(),
                                Expr::value(r.at),
                            ])
                            .into(),
                        );
                }
                DeliveryStatus::Failed => {
                    update = update
                        .col_expr(delivery::Column::Error, Expr::value(r.error.clone()))
                        .col_expr(delivery::Column::ErrorAt, Expr::value(r.at));
                }
                DeliveryStatus::Sent | DeliveryStatus::Suppressed | DeliveryStatus::OptedOut => {}
            }
            update.exec(&txn).await?.rows_affected > 0
        };
        if moved && r.status == DeliveryStatus::Failed {
            fail_message(&txn, r).await?;
        }
        txn.commit().await?;
        if moved {
            outcome.updated += 1;
            continue;
        }

        let known = delivery::Entity::find()
            .filter(delivery::Column::Provider.eq(r.provider))
            .filter(delivery::Column::ProviderMessageId.eq(&r.provider_message_id))
            .one(db)
            .await?;
        if known.is_some() {
            outcome.unchanged += 1;
        } else if still_sending(db, r.message_id).await? {
            outcome.not_yet_recorded += 1;
        } else {
            tracing::info!(
                provider = r.provider,
                provider_message_id = r.provider_message_id,
                status = ?r.status,
                "status for an unknown message"
            );
            outcome.unknown += 1;
        }
    }
    Ok(outcome)
}

/// Marks the message of the reported delivery as failed.
async fn fail_message(txn: &impl ConnectionTrait, r: &StatusReport) -> Result<(), DbErr> {
    let Some(d) = delivery::Entity::find()
        .filter(delivery::Column::Provider.eq(r.provider))
        .filter(delivery::Column::ProviderMessageId.eq(&r.provider_message_id))
        .one(txn)
        .await?
    else {
        return Ok(());
    };
    message::Entity::update_many()
        .col_expr(message::Column::Status, Expr::value(MessageStatus::Failed))
        .col_expr(
            message::Column::UpdatedAt,
            Expr::value(crate::db_time(Utc::now())),
        )
        .filter(message::Column::Id.eq(d.message_id))
        .exec(txn)
        .await?;
    tracing::warn!(
        message_id = %d.message_id,
        provider = r.provider,
        provider_message_id = r.provider_message_id,
        "provider reported the message failed"
    );
    Ok(())
}

/// Whether `id` (our message id) names a message still in the outbox.
async fn still_sending(db: &DatabaseConnection, id: Option<Uuid>) -> Result<bool, DbErr> {
    let Some(id) = id else {
        return Ok(false);
    };
    Ok(message::Entity::find_by_id(id)
        .one(db)
        .await?
        .is_some_and(|m| m.status == MessageStatus::Pending))
}
