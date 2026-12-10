//! The delivery log: finding messages and tracing one from send through
//! every attempt, quiet-hour wait and replay to its final status.
//!
//! What the log shows never includes a message body, and recipients are
//! masked (`+62*******7890`, `a***@e***.com`). After retention the attempts, provider
//! responses and errors are all still there; only the body is gone.

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::crypto::BodyCipher;
use crate::entity::{
    Channel, DeliveryStatus, MessageStatus, delivery, message, message_event, outbox,
};
use crate::mask;

/// Most messages one search returns.
pub const MAX_LIMIT: u64 = 1000;

/// What to search for. Every field narrows the result; all empty: the
/// newest messages.
#[derive(Debug, Clone, Default)]
pub struct MessageFilter {
    /// This message.
    pub message_id: Option<Uuid>,
    /// Messages of this organization.
    pub organization_id: Option<Uuid>,
    /// An address as the caller writes it (`Ada <ADA@example.com>`,
    /// `+62 812-3456-7890`); found even after retention masked it.
    pub recipient: Option<String>,
    /// Messages on this channel.
    pub channel: Option<Channel>,
    /// Messages with this status.
    pub status: Option<MessageStatus>,
    /// Created at or after.
    pub from: Option<DateTime<Utc>>,
    /// Created before.
    pub to: Option<DateTime<Utc>>,
    /// Default 100, at most [`MAX_LIMIT`].
    pub limit: Option<u64>,
    /// Paging: messages older than this id (the last id of the previous page).
    pub before: Option<Uuid>,
}

/// One message as the log shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageSummary {
    /// Message id.
    pub id: Uuid,
    /// Its organization.
    pub organization_id: Uuid,
    /// Its unit.
    pub unit_id: Uuid,
    /// The user it is for, if known.
    pub user_id: Option<Uuid>,
    /// The notification type.
    pub kind: String,
    /// The channel.
    pub channel: Channel,
    /// Masked for WhatsApp.
    pub recipient: String,
    /// The locale asked for.
    pub locale: String,
    /// The caller's idempotency key.
    pub idempotency_key: String,
    /// The message's status.
    pub status: MessageStatus,
    /// Where it ended: `pending`, `sent`, `delivered`, `read`, `failed`,
    /// `suppressed` or `opted_out`.
    pub final_status: String,
    /// Attempts so far.
    pub attempts: i32,
    /// When it was sent to mild-notify.
    pub created_at: DateTime<Utc>,
    /// When its status last changed.
    pub updated_at: DateTime<Utc>,
    /// `None` while the body is kept; when retention deleted it otherwise.
    pub body_deleted_at: Option<DateTime<Utc>>,
}

/// One row of the delivery log.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptRecord {
    /// The delivery row's id.
    pub id: Uuid,
    /// Which attempt (1, 2, ...); `None` when no provider was called.
    pub attempt: Option<i32>,
    /// The provider, or `suppression` / `preferences` when none was called.
    pub provider: String,
    /// Where this delivery is.
    pub status: DeliveryStatus,
    /// The provider's id for the message.
    pub provider_message_id: Option<String>,
    /// What the provider answered.
    pub response: Option<String>,
    /// What went wrong, or why it was skipped. Masked.
    pub error: Option<String>,
    /// When the call was made.
    pub at: DateTime<Utc>,
    /// When the provider reported a failure.
    pub error_at: Option<DateTime<Utc>>,
    /// When the provider reported it delivered.
    pub delivered_at: Option<DateTime<Utc>>,
    /// When the provider reported it read.
    pub read_at: Option<DateTime<Utc>>,
}

/// One line of a message's story.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineEvent {
    /// When it happened.
    pub at: DateTime<Utc>,
    /// What happened, in words.
    pub event: String,
}

/// A message from send to its final status.
#[derive(Debug, Clone, PartialEq)]
pub struct Trace {
    /// The message.
    pub message: MessageSummary,
    /// Every provider call and skip, oldest first.
    pub attempts: Vec<AttemptRecord>,
    /// Still in the outbox: when the next attempt is due.
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// The story, oldest first, ending with the final status.
    pub timeline: Vec<TimelineEvent>,
}

fn is_provider_row(d: &delivery::Model) -> bool {
    d.attempt.is_some()
}

/// `sent`, then whatever the provider reported later (`delivered`, `read`).
fn final_status(m: &message::Model, deliveries: &[delivery::Model]) -> String {
    match m.status {
        MessageStatus::Sent => deliveries
            .iter()
            .filter(|d| is_provider_row(d) && d.status != DeliveryStatus::Failed)
            .max_by_key(|d| d.status.rank())
            .map_or("sent", |d| status_name(d.status))
            .to_owned(),
        other => message_status_name(other).to_owned(),
    }
}

/// The name of a delivery status, as stored (`opted_out`, ...).
pub fn status_name(s: DeliveryStatus) -> &'static str {
    match s {
        DeliveryStatus::Sent => "sent",
        DeliveryStatus::Delivered => "delivered",
        DeliveryStatus::Read => "read",
        DeliveryStatus::Failed => "failed",
        DeliveryStatus::Suppressed => "suppressed",
        DeliveryStatus::OptedOut => "opted_out",
    }
}

/// The name of a message status, as stored.
pub fn message_status_name(s: MessageStatus) -> &'static str {
    match s {
        MessageStatus::Pending => "pending",
        MessageStatus::Sent => "sent",
        MessageStatus::Failed => "failed",
        MessageStatus::Suppressed => "suppressed",
        MessageStatus::OptedOut => "opted_out",
    }
}

fn summary(m: &message::Model, deliveries: &[delivery::Model]) -> MessageSummary {
    MessageSummary {
        id: m.id,
        organization_id: m.organization_id,
        unit_id: m.unit_id,
        user_id: m.user_id,
        kind: m.kind.clone(),
        channel: m.channel,
        recipient: mask::recipient(m.channel, &m.recipient),
        locale: m.locale.clone(),
        idempotency_key: m.idempotency_key.clone(),
        status: m.status,
        final_status: final_status(m, deliveries),
        attempts: deliveries
            .iter()
            .filter_map(|d| d.attempt)
            .max()
            .unwrap_or(0),
        created_at: m.created_at,
        updated_at: m.updated_at,
        body_deleted_at: m.body_deleted_at,
    }
}

/// Messages matching `filter`, newest first.
pub async fn find_messages(
    db: &impl ConnectionTrait,
    cipher: &BodyCipher,
    filter: &MessageFilter,
) -> Result<Vec<MessageSummary>, DbErr> {
    let mut q = message::Entity::find();
    if let Some(id) = filter.message_id {
        q = q.filter(message::Column::Id.eq(id));
    }
    if let Some(org) = filter.organization_id {
        q = q.filter(message::Column::OrganizationId.eq(org));
    }
    if let Some(channel) = filter.channel {
        q = q.filter(message::Column::Channel.eq(channel));
    }
    if let Some(status) = filter.status {
        q = q.filter(message::Column::Status.eq(status));
    }
    if let Some(from) = filter.from {
        q = q.filter(message::Column::CreatedAt.gte(from));
    }
    if let Some(to) = filter.to {
        q = q.filter(message::Column::CreatedAt.lt(to));
    }
    if let Some(before) = filter.before {
        q = q.filter(message::Column::Id.lt(before));
    }
    if let Some(recipient) = &filter.recipient {
        // The address could be for any channel unless one is given; the
        // hashes under the current and old keys all count.
        let channels = filter.channel.map_or(Channel::ALL.to_vec(), |c| vec![c]);
        let hashes: Vec<String> = channels
            .iter()
            .flat_map(|c| cipher.recipient_hashes(*c, recipient))
            .collect();
        q = q.filter(message::Column::RecipientHash.is_in(hashes));
    }
    let messages = q
        .order_by_desc(message::Column::Id)
        .limit(filter.limit.unwrap_or(100).clamp(1, MAX_LIMIT))
        .all(db)
        .await?;

    let ids: Vec<Uuid> = messages.iter().map(|m| m.id).collect();
    let deliveries = delivery::Entity::find()
        .filter(delivery::Column::MessageId.is_in(ids))
        .all(db)
        .await?;
    Ok(messages
        .iter()
        .map(|m| {
            let mine: Vec<delivery::Model> = deliveries
                .iter()
                .filter(|d| d.message_id == m.id)
                .cloned()
                .collect();
            summary(m, &mine)
        })
        .collect())
}

/// One message from send through every attempt to its final status.
pub async fn trace(db: &impl ConnectionTrait, message_id: Uuid) -> Result<Option<Trace>, DbErr> {
    let Some(m) = message::Entity::find_by_id(message_id).one(db).await? else {
        return Ok(None);
    };
    let deliveries = delivery::Entity::find()
        .filter(delivery::Column::MessageId.eq(message_id))
        .order_by_asc(delivery::Column::Id)
        .all(db)
        .await?;
    let queued = outbox::Entity::find()
        .filter(outbox::Column::MessageId.eq(message_id))
        .one(db)
        .await?;
    let events = message_event::Entity::find()
        .filter(message_event::Column::MessageId.eq(message_id))
        .order_by_asc(message_event::Column::At)
        .order_by_asc(message_event::Column::Id)
        .all(db)
        .await?;

    // Everything shown is masked, even rows written before masking existed.
    let scrub = |t: &str| mask::scrub(t, m.channel, &m.recipient);
    let attempts: Vec<AttemptRecord> = deliveries
        .iter()
        .map(|d| AttemptRecord {
            id: d.id,
            attempt: d.attempt,
            provider: d.provider.clone(),
            status: d.status,
            provider_message_id: d.provider_message_id.clone(),
            response: d.provider_response.as_deref().map(scrub),
            error: d.error.as_deref().map(scrub),
            at: d.created_at,
            error_at: d.error_at,
            delivered_at: d.delivered_at,
            read_at: d.read_at,
        })
        .collect();

    // (sort key, event). A provider's report is placed after the attempt it
    // is about even if the provider's clock says otherwise; it still shows
    // the time the provider reported.
    let mut timeline: Vec<(DateTime<Utc>, TimelineEvent)> = vec![(
        m.created_at,
        TimelineEvent {
            at: m.created_at,
            event: format!(
                "sent to mild-notify: {} by {} to {}",
                m.kind,
                m.channel,
                mask::recipient(m.channel, &m.recipient)
            ),
        },
    )];
    // Before the attempts: a refused replay comes before the "not sent" row
    // it wrote at the same moment.
    for e in &events {
        let what = match e.kind.as_str() {
            message_event::DEFERRED => "waiting for quiet hours",
            message_event::REPLAYED => "replay",
            other => other,
        };
        let event = match e.detail.as_deref() {
            Some(d) => format!("{what}: {}", scrub(d)),
            None => what.to_owned(),
        };
        timeline.push((e.at, TimelineEvent { at: e.at, event }));
    }
    for a in &attempts {
        let head = match a.attempt {
            Some(n) => format!("attempt {n}: {}", a.provider),
            None => "not sent".to_owned(),
        };
        let event = match a.status {
            DeliveryStatus::Suppressed | DeliveryStatus::OptedOut => {
                format!("{head}: {}", a.error.as_deref().unwrap_or("blocked"))
            }
            DeliveryStatus::Failed if a.provider_message_id.is_none() => {
                format!(
                    "{head} failed: {}",
                    a.error.as_deref().unwrap_or("no error recorded")
                )
            }
            _ => format!(
                "{head} accepted it{}",
                a.provider_message_id
                    .as_deref()
                    .map(|id| format!(" (id {id})"))
                    .unwrap_or_default()
            ),
        };
        timeline.push((a.at, TimelineEvent { at: a.at, event }));
        // What the provider reported later.
        let mut report = |at: DateTime<Utc>, event: String| {
            timeline.push((at.max(a.at), TimelineEvent { at, event }));
        };
        if let Some(t) = a.delivered_at {
            report(t, format!("{} reports delivered", a.provider));
        }
        if let Some(t) = a.read_at {
            report(t, format!("{} reports read", a.provider));
        }
        if a.provider_message_id.is_some() && a.status == DeliveryStatus::Failed {
            report(
                a.error_at.unwrap_or(a.at),
                format!(
                    "{} reports failed: {}",
                    a.provider,
                    a.error.as_deref().unwrap_or("no details")
                ),
            );
        }
    }
    if let Some(q) = &queued {
        let event = format!("next attempt due (attempt {})", q.attempt + 1);
        timeline.push((
            q.next_at,
            TimelineEvent {
                at: q.next_at,
                event,
            },
        ));
    }
    if let Some(t) = m.body_deleted_at {
        let event = "body deleted by retention".to_owned();
        timeline.push((t, TimelineEvent { at: t, event }));
    }
    // Stable: equal keys keep the order they were added in.
    timeline.sort_by_key(|(key, _)| *key);
    let mut timeline: Vec<TimelineEvent> = timeline.into_iter().map(|(_, e)| e).collect();
    let message = summary(&m, &deliveries);
    timeline.push(TimelineEvent {
        at: m.updated_at,
        event: format!("final status: {}", message.final_status),
    });

    Ok(Some(Trace {
        message,
        attempts,
        next_attempt_at: queued.map(|q| q.next_at),
        timeline,
    }))
}

impl MessageSummary {
    /// As JSON (what `mild-notify messages list --json` prints).
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "organization_id": self.organization_id,
            "unit_id": self.unit_id,
            "user_id": self.user_id,
            "type": self.kind,
            "channel": self.channel.as_str(),
            "recipient": self.recipient,
            "locale": self.locale,
            "idempotency_key": self.idempotency_key,
            "status": message_status_name(self.status),
            "final_status": self.final_status,
            "attempts": self.attempts,
            "created_at": self.created_at.to_rfc3339(),
            "updated_at": self.updated_at.to_rfc3339(),
            "body": if self.body_deleted_at.is_some() { "deleted" } else { "kept, encrypted" },
            "body_deleted_at": self.body_deleted_at.map(|t| t.to_rfc3339()),
        })
    }
}

impl Trace {
    /// As JSON (what `mild-notify messages trace --json` prints).
    pub fn to_json(&self) -> Value {
        json!({
            "message": self.message.to_json(),
            "attempts": self.attempts.iter().map(|a| json!({
                "attempt": a.attempt,
                "provider": a.provider,
                "status": status_name(a.status),
                "provider_message_id": a.provider_message_id,
                "response": a.response,
                "error": a.error,
                "at": a.at.to_rfc3339(),
                "error_at": a.error_at.map(|t| t.to_rfc3339()),
                "delivered_at": a.delivered_at.map(|t| t.to_rfc3339()),
                "read_at": a.read_at.map(|t| t.to_rfc3339()),
            })).collect::<Vec<_>>(),
            "next_attempt_at": self.next_attempt_at.map(|t| t.to_rfc3339()),
            "timeline": self.timeline.iter().map(|e| json!({
                "at": e.at.to_rfc3339(),
                "event": e.event,
            })).collect::<Vec<_>>(),
        })
    }
}
