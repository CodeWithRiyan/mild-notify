//! What each user wants to receive, and when.
//!
//! - Preferences: per user, channel and notification type, enabled or not.
//!   `type = "*"` covers every type of the channel; a specific type wins
//!   over it. No row: enabled.
//! - Quiet hours: per user, a local time window in the user's time zone
//!   (may cross midnight). Non-urgent email and WhatsApp messages wait until
//!   it ends; urgent types and the in-app inbox do not wait.
//!
//! Users manage both through the inbox API (`/preferences`).

use chrono::{DateTime, Duration, LocalResult, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
};
use uuid::Uuid;

use crate::entity::{Channel, preference, quiet_hours};
use crate::templates::NotificationType;

pub use crate::entity::preference::Model as Preference;
pub use crate::entity::quiet_hours::Model as QuietHours;

/// `type` meaning every notification type of the channel.
pub const ALL_TYPES: &str = "*";

/// Why a preference or quiet hours were refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreferenceError {
    /// Not a notification type.
    #[error("unknown notification type {0:?}")]
    UnknownType(String),
    /// The type is not sent on that channel.
    #[error("notification type {kind:?} is not sent on {channel}")]
    UnsupportedChannel {
        /// The type.
        kind: String,
        /// The channel it is not sent on.
        channel: Channel,
    },
    /// Not an IANA time zone name.
    #[error("unknown time zone {0:?} (use an IANA name like Asia/Jakarta)")]
    TimeZone(String),
    /// Quiet hours that start and end at the same time.
    #[error("quiet hours must not start and end at the same time")]
    EmptyWindow,
}

/// Turns `kind` (or [`ALL_TYPES`]) on or off for `user` on `channel`.
pub async fn set(
    db: &impl ConnectionTrait,
    user: Uuid,
    channel: Channel,
    kind: &str,
    enabled: bool,
) -> Result<Result<(), PreferenceError>, DbErr> {
    if kind != ALL_TYPES {
        let Some(t) = NotificationType::find(kind) else {
            return Ok(Err(PreferenceError::UnknownType(kind.to_owned())));
        };
        if !t.supports(channel) {
            return Ok(Err(PreferenceError::UnsupportedChannel {
                kind: kind.to_owned(),
                channel,
            }));
        }
    }
    preference::Entity::insert(preference::ActiveModel {
        id: Set(Uuid::now_v7()),
        user_id: Set(user),
        channel: Set(channel),
        kind: Set(kind.to_owned()),
        enabled: Set(enabled),
        updated_at: Set(crate::db_time(Utc::now())),
    })
    .on_conflict(
        OnConflict::columns([
            preference::Column::UserId,
            preference::Column::Channel,
            preference::Column::Kind,
        ])
        .update_columns([preference::Column::Enabled, preference::Column::UpdatedAt])
        .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(Ok(()))
}

/// `user`'s preferences, by channel and type.
pub async fn list(db: &impl ConnectionTrait, user: Uuid) -> Result<Vec<Preference>, DbErr> {
    preference::Entity::find()
        .filter(preference::Column::UserId.eq(user))
        .order_by_asc(preference::Column::Channel)
        .order_by_asc(preference::Column::Kind)
        .all(db)
        .await
}

/// Why `user` does not want `kind` on `channel`, or `None` if they do.
pub async fn opted_out(
    db: &impl ConnectionTrait,
    user: Uuid,
    channel: Channel,
    kind: &str,
) -> Result<Option<String>, DbErr> {
    let rows = preference::Entity::find()
        .filter(preference::Column::UserId.eq(user))
        .filter(preference::Column::Channel.eq(channel))
        .filter(preference::Column::Kind.is_in([kind, ALL_TYPES]))
        .all(db)
        .await?;
    let specific = rows.iter().find(|p| p.kind == kind);
    let general = rows.iter().find(|p| p.kind == ALL_TYPES);
    Ok(match specific.or(general) {
        Some(p) if !p.enabled => Some(if p.kind == ALL_TYPES {
            format!("opted out: the user turned off all {channel} messages")
        } else {
            format!("opted out: the user turned off {kind} on {channel}")
        }),
        _ => None,
    })
}

/// Sets `user`'s quiet hours: from `starts_at` to `ends_at` local time in `time_zone`.
pub async fn set_quiet_hours(
    db: &impl ConnectionTrait,
    user: Uuid,
    time_zone: &str,
    starts_at: NaiveTime,
    ends_at: NaiveTime,
) -> Result<Result<(), PreferenceError>, DbErr> {
    if time_zone.parse::<Tz>().is_err() {
        return Ok(Err(PreferenceError::TimeZone(time_zone.to_owned())));
    }
    if starts_at == ends_at {
        return Ok(Err(PreferenceError::EmptyWindow));
    }
    quiet_hours::Entity::insert(quiet_hours::ActiveModel {
        user_id: Set(user),
        time_zone: Set(time_zone.to_owned()),
        starts_at: Set(starts_at),
        ends_at: Set(ends_at),
        updated_at: Set(crate::db_time(Utc::now())),
    })
    .on_conflict(
        OnConflict::column(quiet_hours::Column::UserId)
            .update_columns([
                quiet_hours::Column::TimeZone,
                quiet_hours::Column::StartsAt,
                quiet_hours::Column::EndsAt,
                quiet_hours::Column::UpdatedAt,
            ])
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(Ok(()))
}

/// Removes `user`'s quiet hours; returns whether they had any.
pub async fn clear_quiet_hours(db: &impl ConnectionTrait, user: Uuid) -> Result<bool, DbErr> {
    Ok(quiet_hours::Entity::delete_by_id(user)
        .exec(db)
        .await?
        .rows_affected
        > 0)
}

/// `user`'s quiet hours, if set.
pub async fn quiet_hours(
    db: &impl ConnectionTrait,
    user: Uuid,
) -> Result<Option<QuietHours>, DbErr> {
    quiet_hours::Entity::find_by_id(user).one(db).await
}

/// If `now` falls in the quiet hours, when they end; else `None`.
pub fn quiet_until(q: &QuietHours, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let tz: Tz = q.time_zone.parse().ok()?;
    let local = now.with_timezone(&tz);
    let t = local.time();
    let (start, end) = (q.starts_at, q.ends_at);
    let quiet = if start < end {
        t >= start && t < end
    } else {
        // Crosses midnight, e.g. 22:00-07:00.
        t >= start || t < end
    };
    if !quiet {
        return None;
    }
    let end_date = if start < end || t < end {
        local.date_naive()
    } else {
        local.date_naive() + Duration::days(1)
    };
    let end_local = end_date.and_time(end);
    let end_utc = match tz.from_local_datetime(&end_local) {
        LocalResult::Single(t) => t,
        // Clocks went back: the first of the two moments.
        LocalResult::Ambiguous(first, _) => first,
        // Clocks went forward over the end time: an hour later exists.
        LocalResult::None => tz
            .from_local_datetime(&(end_local + Duration::hours(1)))
            .earliest()?,
    };
    Some(end_utc.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(tz: &str, start: &str, end: &str) -> QuietHours {
        QuietHours {
            user_id: Uuid::nil(),
            time_zone: tz.into(),
            starts_at: NaiveTime::parse_from_str(start, "%H:%M").unwrap(),
            ends_at: NaiveTime::parse_from_str(end, "%H:%M").unwrap(),
            updated_at: Utc::now(),
        }
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn overnight_window_in_jakarta() {
        // Jakarta is UTC+7: 22:00-07:00 local is 15:00-00:00 UTC.
        let w = q("Asia/Jakarta", "22:00", "07:00");
        assert_eq!(
            quiet_until(&w, utc("2026-11-21T14:59:00Z")),
            None,
            "21:59 local"
        );
        assert_eq!(
            quiet_until(&w, utc("2026-11-21T15:00:00Z")),
            Some(utc("2026-11-22T00:00:00Z")),
            "22:00 local"
        );
        assert_eq!(
            quiet_until(&w, utc("2026-11-21T20:30:00Z")),
            Some(utc("2026-11-22T00:00:00Z")),
            "03:30 local"
        );
        assert_eq!(
            quiet_until(&w, utc("2026-11-22T00:00:00Z")),
            None,
            "07:00 local"
        );
    }

    #[test]
    fn daytime_window() {
        let w = q("UTC", "12:00", "13:00");
        assert_eq!(
            quiet_until(&w, utc("2026-11-21T12:30:00Z")),
            Some(utc("2026-11-21T13:00:00Z"))
        );
        assert_eq!(quiet_until(&w, utc("2026-11-21T13:30:00Z")), None);
    }

    #[test]
    fn daylight_saving_change() {
        // Europe/Amsterdam springs forward on 2026-03-29 at 02:00 -> 03:00.
        // Quiet hours ending at 02:30 (a time that does not exist that night)
        // end at 03:30 local = 01:30 UTC.
        let w = q("Europe/Amsterdam", "22:00", "02:30");
        assert_eq!(
            quiet_until(&w, utc("2026-03-28T23:00:00Z")),
            Some(utc("2026-03-29T01:30:00Z"))
        );
    }
}
