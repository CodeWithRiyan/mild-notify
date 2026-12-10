//! Enqueueing notifications inside the caller's transaction.

use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect,
    QueryTrait, TransactionTrait,
};
use serde_json::Value;
use uuid::Uuid;

use crate::crypto::BodyCipher;
use crate::entity::{Channel, MessageStatus, message, outbox};
use crate::gate;
use crate::templates::NotificationType;
use crate::{Error, db_time};

/// Longest accepted idempotency key, in bytes (`varchar(255)`).
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 255;

/// A notification to send. Build one with [`Notification::new`].
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// The organization (tenant) the message belongs to.
    pub organization_id: Uuid,
    /// The unit of the organization.
    pub unit_id: Uuid,
    /// Caller-chosen key. Within an organization, each channel delivers at most
    /// one message per key; sending the same key again returns
    /// [`SendOutcome::Duplicate`].
    pub idempotency_key: String,
    /// Notification type, e.g. `password_reset`: one of
    /// [`NOTIFICATION_TYPES`](crate::templates::NOTIFICATION_TYPES).
    pub kind: String,
    /// How to deliver it.
    pub channel: Channel,
    /// Email address, phone number, or user id (inbox), depending on the channel.
    pub recipient: String,
    /// BCP 47 language tag, e.g. `id-ID`. Templates exist for `id` and `en`;
    /// other languages get `en`.
    pub locale: String,
    /// Template variables, a JSON object with exactly the variables the
    /// notification type declares. Stored encrypted.
    pub variables: Value,
    /// The user the message is for, if known: their preferences and quiet
    /// hours apply. Inbox messages are always for their recipient.
    pub user_id: Option<Uuid>,
}

impl Notification {
    /// A notification with locale `en`, no variables and no user; add them with the methods below.
    pub fn new(
        organization_id: Uuid,
        unit_id: Uuid,
        channel: Channel,
        kind: impl Into<String>,
        recipient: impl Into<String>,
        idempotency_key: impl Into<String>,
    ) -> Self {
        Self {
            organization_id,
            unit_id,
            idempotency_key: idempotency_key.into(),
            kind: kind.into(),
            channel,
            recipient: recipient.into(),
            locale: "en".to_owned(),
            variables: Value::Object(Default::default()),
            user_id: None,
        }
    }

    /// The user this message is for (their preferences and quiet hours apply).
    pub fn user(mut self, user_id: Uuid) -> Self {
        self.user_id = Some(user_id);
        self
    }

    /// The recipient's language, e.g. `id-ID` (default `en`).
    pub fn locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = locale.into();
        self
    }

    /// The template variables: a JSON object with exactly the type's variables.
    pub fn variables(mut self, variables: Value) -> Self {
        self.variables = variables;
        self
    }

    fn validate(&self) -> Result<(), Error> {
        let key = &self.idempotency_key;
        if key.trim().is_empty() {
            return Err(Error::Invalid("idempotency_key is empty".into()));
        }
        if key.len() > MAX_IDEMPOTENCY_KEY_LEN {
            return Err(Error::Invalid(format!(
                "idempotency_key is longer than {MAX_IDEMPOTENCY_KEY_LEN} bytes"
            )));
        }
        let kind = NotificationType::find(&self.kind)
            .ok_or_else(|| Error::Invalid(format!("unknown notification type {:?}", self.kind)))?;
        if !kind.supports(self.channel) {
            return Err(Error::Invalid(format!(
                "notification type {:?} does not support channel {}",
                self.kind, self.channel
            )));
        }
        if self.recipient.trim().is_empty() {
            return Err(Error::Invalid("recipient is empty".into()));
        }
        if self.channel == Channel::Inbox && Uuid::parse_str(self.recipient.trim()).is_err() {
            return Err(Error::Invalid(format!(
                "inbox recipient must be a user id (UUID), got {:?}",
                self.recipient
            )));
        }
        kind.check_variables(&self.variables)
            .map_err(Error::Invalid)
    }
}

/// What [`send`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// A new message and its outbox row were written.
    Enqueued(Uuid),
    /// A message with the same organization, channel and idempotency key
    /// already exists (committed, or earlier in this transaction). Nothing was
    /// written; this is its id.
    Duplicate(Uuid),
    /// The recipient is on the suppression list. The message was stored with
    /// status `suppressed` and a `suppressed` delivery carrying `reason`, and
    /// it will not be sent.
    Suppressed {
        /// The stored message.
        message_id: Uuid,
        /// Why the address is suppressed.
        reason: String,
    },
    /// The user turned this channel or type off. Stored as `opted_out`, with
    /// an `opted_out` delivery carrying `reason`; not sent.
    OptedOut {
        /// The stored message.
        message_id: Uuid,
        /// Which preference.
        reason: String,
    },
}

impl SendOutcome {
    /// The message's id, whatever the outcome.
    pub fn message_id(&self) -> Uuid {
        match self {
            SendOutcome::Enqueued(id)
            | SendOutcome::Duplicate(id)
            | SendOutcome::Suppressed { message_id: id, .. }
            | SendOutcome::OptedOut { message_id: id, .. } => *id,
        }
    }

    /// Whether this key was sent before.
    pub fn is_duplicate(&self) -> bool {
        matches!(self, SendOutcome::Duplicate(_))
    }

    /// Whether the address is suppressed.
    pub fn is_suppressed(&self) -> bool {
        matches!(self, SendOutcome::Suppressed { .. })
    }

    /// Whether the user opted out.
    pub fn is_opted_out(&self) -> bool {
        matches!(self, SendOutcome::OptedOut { .. })
    }
}

/// Writes the message and its outbox row through `tx`, the caller's
/// transaction.
///
/// Nothing is delivered here. A [`crate::Worker`] sees the outbox row only
/// once `tx` commits, so if the caller rolls back, the message is never sent.
/// Both rows are written inside a savepoint (or their own transaction when
/// `tx` is a plain connection), so they are stored together or not at all.
///
/// A duplicate idempotency key does not raise a database error, so the
/// caller's transaction stays usable: the insert uses `ON CONFLICT DO NOTHING`.
///
/// A recipient on the suppression list, or a user who turned this off, is
/// not enqueued: see [`SendOutcome::Suppressed`] and [`SendOutcome::OptedOut`].
///
/// The variables are stored encrypted with `cipher` (see [`crate::crypto`]).
pub async fn send<C>(
    tx: &C,
    cipher: &BodyCipher,
    notification: Notification,
) -> Result<SendOutcome, Error>
where
    C: ConnectionTrait + TransactionTrait,
{
    notification.validate()?;
    let now = db_time(Utc::now());
    let message_id = Uuid::now_v7();
    let Notification {
        organization_id,
        unit_id,
        idempotency_key,
        kind,
        channel,
        recipient,
        locale,
        variables,
        user_id,
    } = notification;
    // An inbox message is for its recipient (validated to be a user id).
    let user_id = match channel {
        Channel::Inbox => Uuid::parse_str(recipient.trim()).ok(),
        _ => user_id,
    };

    let recipient_for_hash = recipient.clone();
    let txn = tx.begin().await?;
    let blocked = gate::check(&txn, channel, &recipient, user_id, &kind).await?;

    let insert_message = message::Entity::insert(message::ActiveModel {
        id: Set(message_id),
        organization_id: Set(organization_id),
        unit_id: Set(unit_id),
        idempotency_key: Set(idempotency_key.clone()),
        kind: Set(kind),
        recipient: Set(recipient),
        channel: Set(channel),
        locale: Set(locale),
        variables: Set(None),
        status: Set(blocked
            .as_ref()
            .map_or(MessageStatus::Pending, gate::Blocked::message_status)),
        created_at: Set(now),
        updated_at: Set(now),
        user_id: Set(user_id),
        body: Set(Some(cipher.seal_json(message_id, &variables))),
        body_deleted_at: Set(None),
        recipient_hash: Set(Some(cipher.recipient_hash(channel, &recipient_for_hash))),
    })
    .on_conflict(
        OnConflict::columns([
            message::Column::OrganizationId,
            message::Column::Channel,
            message::Column::IdempotencyKey,
        ])
        .do_nothing()
        .to_owned(),
    )
    .build(txn.get_database_backend());

    if txn.execute(insert_message).await?.rows_affected() == 0 {
        let existing: Uuid = message::Entity::find()
            .select_only()
            .column(message::Column::Id)
            .filter(message::Column::OrganizationId.eq(organization_id))
            .filter(message::Column::Channel.eq(channel))
            .filter(message::Column::IdempotencyKey.eq(&idempotency_key))
            .into_tuple()
            .one(&txn)
            .await?
            .ok_or_else(|| {
                sea_orm::DbErr::Custom("idempotency conflict but no existing message found".into())
            })?;
        txn.commit().await?;
        tracing::debug!(%existing, %channel, idempotency_key, "duplicate notification ignored");
        return Ok(SendOutcome::Duplicate(existing));
    }

    if let Some(blocked) = blocked {
        gate::record(&txn, message_id, &blocked, now).await?;
        txn.commit().await?;
        tracing::info!(%message_id, %channel, reason = blocked.reason(), "not sent");
        let reason = blocked.reason().to_owned();
        return Ok(match blocked {
            gate::Blocked::Suppressed(_) => SendOutcome::Suppressed { message_id, reason },
            gate::Blocked::OptedOut(_) => SendOutcome::OptedOut { message_id, reason },
        });
    }

    outbox::Entity::insert(outbox::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(message_id),
        attempt: Set(0),
        next_at: Set(now),
        lease_until: Set(None),
        lease_token: Set(None),
    })
    .exec_without_returning(&txn)
    .await?;

    txn.commit().await?;
    Ok(SendOutcome::Enqueued(message_id))
}
