//! The mild-notify server and its management commands. Configuration comes
//! from the environment (`DATABASE_URL`, secrets, ...); see
//! `mild_notify::server`. Lists shared by every instance (suppressions, CORS
//! origins) live in the database and are managed with the subcommands below.

use std::process::ExitCode;

use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use mild_notify::{Channel, cors, db, replay, retention, server, settings, suppression, trace};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "mild-notify",
    version,
    about = "Notifications: outbox workers, inbox API, webhooks"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Serve,
    /// Run pending database migrations, then exit.
    Migrate,
    /// Addresses that are never sent to, until removed.
    Suppressions {
        #[command(subcommand)]
        action: SuppressionAction,
    },
    /// Browser origins allowed to call the inbox API (CORS).
    Cors {
        #[command(subcommand)]
        action: CorsAction,
    },
    /// Settings shared by every instance (stored in the database).
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },
    /// Message bodies: delete those past the retention period.
    Retention {
        #[command(subcommand)]
        action: RetentionAction,
    },
    /// Messages.
    Messages {
        #[command(subcommand)]
        action: MessageAction,
    },
}

#[derive(Subcommand)]
enum SettingsAction {
    /// Every setting, its value (or default) and what it does.
    List,
    /// One setting's value.
    Get { key: String },
    /// Change a setting; every instance picks it up without a restart.
    Set { key: String, value: String },
    /// Back to the default.
    Unset { key: String },
}

#[derive(Subcommand)]
enum RetentionAction {
    /// Delete bodies older than the retention period now.
    Run {
        /// Instead of the `retention.days` setting.
        #[arg(long)]
        days: Option<u32>,
    },
}

#[derive(Subcommand)]
enum MessageAction {
    /// Find messages, newest first. Bodies are never shown; addresses are
    /// masked.
    List {
        #[arg(long)]
        id: Option<Uuid>,
        /// As written, e.g. "+62 812-3456-7890" or ada@example.com
        /// (found even after retention masked it).
        #[arg(long)]
        recipient: Option<String>,
        #[arg(long)]
        channel: Option<ChannelArg>,
        #[arg(long)]
        status: Option<StatusArg>,
        #[arg(long)]
        organization: Option<Uuid>,
        /// Created at or after: 2026-11-01 or 2026-11-01T08:00:00Z.
        #[arg(long)]
        from: Option<String>,
        /// Created before (a day: up to the end of that day).
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u64,
        /// Older than this message id (paging).
        #[arg(long)]
        before: Option<Uuid>,
        #[arg(long)]
        json: bool,
    },
    /// One message from send through every attempt to its final status.
    Trace {
        message_id: Uuid,
        #[arg(long)]
        json: bool,
    },
    /// Send a failed (or suppressed, or opted-out) message again, checking
    /// the current suppression list and preferences first.
    Replay { message_id: Uuid },
}

#[derive(Clone, Copy, ValueEnum)]
enum StatusArg {
    Pending,
    Sent,
    Failed,
    Suppressed,
    OptedOut,
}

impl From<StatusArg> for mild_notify::MessageStatus {
    fn from(s: StatusArg) -> Self {
        use mild_notify::MessageStatus as M;
        match s {
            StatusArg::Pending => M::Pending,
            StatusArg::Sent => M::Sent,
            StatusArg::Failed => M::Failed,
            StatusArg::Suppressed => M::Suppressed,
            StatusArg::OptedOut => M::OptedOut,
        }
    }
}

/// `2026-11-01T08:00:00Z`, or a day `2026-11-01` (its start; with
/// `end_of_day`, the start of the next day).
fn parse_time(value: &str, end_of_day: bool) -> Result<chrono::DateTime<Utc>> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(value) {
        return Ok(t.with_timezone(&Utc));
    }
    let day = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        format!("{value:?} is not a date (2026-11-01) or time (2026-11-01T08:00:00Z)")
    })?;
    let day = if end_of_day {
        day.succ_opt().ok_or("date out of range")?
    } else {
        day
    };
    Ok(day.and_hms_opt(0, 0, 0).expect("midnight").and_utc())
}

#[derive(Subcommand)]
enum SuppressionAction {
    /// Show suppressed addresses, newest first.
    List {
        #[arg(long)]
        channel: Option<ChannelArg>,
        #[arg(long, default_value_t = 100)]
        limit: u64,
    },
    /// Stop sending to an address.
    Add {
        channel: ChannelArg,
        address: String,
        #[arg(long, default_value = suppression::MANUAL)]
        reason: String,
        #[arg(long)]
        detail: Option<String>,
    },
    /// Allow sending to an address again.
    Remove {
        channel: ChannelArg,
        address: String,
    },
}

#[derive(Subcommand)]
enum CorsAction {
    /// Show the allowed origins.
    List,
    /// Allow an origin, e.g. https://app.client.example
    Add {
        origin: String,
        #[arg(long)]
        organization: Option<Uuid>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Disallow an origin.
    Remove { origin: String },
}

#[derive(Clone, Copy, ValueEnum)]
enum ChannelArg {
    Email,
    Whatsapp,
    Inbox,
}

impl From<ChannelArg> for Channel {
    fn from(c: ChannelArg) -> Channel {
        match c {
            ChannelArg::Email => Channel::Email,
            ChannelArg::Whatsapp => Channel::WhatsApp,
            ChannelArg::Inbox => Channel::Inbox,
        }
    }
}

type Result<T> = std::result::Result<T, server::BoxError>;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let serving = matches!(cli.command, None | Some(Command::Serve));
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            // Postgres NOTICEs ("already exists, skipping") are not news;
            // management commands only report problems.
            EnvFilter::new(if serving {
                "info,sqlx::postgres::notice=warn"
            } else {
                "warn"
            })
        }))
        .with_writer(std::io::stderr)
        .init();
    let result = match cli.command {
        None | Some(Command::Serve) => server::run(mild_notify::Env::process()).await,
        Some(Command::Migrate) => migrate().await,
        Some(Command::Suppressions { action }) => suppressions(action).await,
        Some(Command::Cors { action }) => cors_origins(action).await,
        Some(Command::Settings { action }) => settings_cmd(action).await,
        Some(Command::Retention { action }) => retention_cmd(action).await,
        Some(Command::Messages { action }) => messages_cmd(action).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mild-notify: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn migrate() -> Result<()> {
    let db = db::connect_from_env().await?;
    server::migrate(&db).await?;
    println!("migrations up to date");
    Ok(())
}

async fn suppressions(action: SuppressionAction) -> Result<()> {
    let db = db::connect_from_env().await?;
    match action {
        SuppressionAction::List { channel, limit } => {
            for s in suppression::list(&db, channel.map(Channel::from), limit).await? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    s.channel,
                    s.address,
                    s.reason,
                    s.source,
                    s.suppressed_at.to_rfc3339(),
                    s.detail.unwrap_or_default()
                );
            }
        }
        SuppressionAction::Add {
            channel,
            address,
            reason,
            detail,
        } => {
            let added = suppression::add(
                &db,
                channel.into(),
                &address,
                &reason,
                "cli",
                detail.as_deref(),
                Utc::now(),
            )
            .await??;
            println!(
                "{}",
                if added {
                    "suppressed"
                } else {
                    "already suppressed"
                }
            );
        }
        SuppressionAction::Remove { channel, address } => {
            if suppression::remove(&db, channel.into(), &address).await? {
                println!("removed: {address} will be sent to again");
            } else {
                return Err(format!(
                    "{address} is not on the {} suppression list",
                    Channel::from(channel)
                )
                .into());
            }
        }
    }
    Ok(())
}

async fn cors_origins(action: CorsAction) -> Result<()> {
    let db = db::connect_from_env().await?;
    match action {
        CorsAction::List => {
            for o in cors::list(&db).await? {
                let org = o.organization_id.map(|u| u.to_string()).unwrap_or_default();
                println!("{}\t{org}\t{}", o.origin, o.note.unwrap_or_default());
            }
        }
        CorsAction::Add {
            origin,
            organization,
            note,
        } => {
            let added = cors::add(&db, &origin, organization, note.as_deref()).await??;
            println!("{}", if added { "allowed" } else { "already allowed" });
        }
        CorsAction::Remove { origin } => {
            if cors::remove(&db, &origin).await? {
                println!("removed");
            } else {
                return Err(format!("{origin} was not allowed").into());
            }
        }
    }
    Ok(())
}

async fn settings_cmd(action: SettingsAction) -> Result<()> {
    let db = db::connect_from_env().await?;
    match action {
        SettingsAction::List => {
            let stored = settings::load(&db).await?;
            for s in settings::SETTINGS {
                let value = match (stored.get(s.key), s.default) {
                    (Some(v), _) => v.clone(),
                    (None, Some(d)) => format!("{d} (default)"),
                    (None, None) => "(not set)".into(),
                };
                println!("{}\t{value}\t{}", s.key, s.description);
            }
        }
        SettingsAction::Get { key } => {
            let setting =
                settings::find(&key).ok_or_else(|| settings::SettingError::Unknown(key.clone()))?;
            match settings::load(&db).await?.get(&key) {
                Some(v) => println!("{v}"),
                None => match setting.default {
                    Some(d) => println!("{d} (default)"),
                    None => return Err(format!("{key} is not set").into()),
                },
            }
        }
        SettingsAction::Set { key, value } => {
            let stored = settings::set(&db, &key, &value).await??;
            println!("{key} = {stored}");
        }
        SettingsAction::Unset { key } => {
            let removed = settings::unset(&db, &key).await??;
            println!(
                "{}",
                if removed {
                    "unset: back to the default"
                } else {
                    "was not set"
                }
            );
        }
    }
    Ok(())
}

async fn retention_cmd(action: RetentionAction) -> Result<()> {
    let db = db::connect_from_env().await?;
    match action {
        RetentionAction::Run { days } => {
            let days = match days {
                Some(d) => d,
                None => settings::load(&db)
                    .await?
                    .get("retention.days")
                    .and_then(|d| d.parse().ok())
                    .unwrap_or(retention::DEFAULT_DAYS),
            };
            let cipher = mild_notify::BodyCipher::from_env(&mild_notify::Env::process())?;
            let deleted = retention::run(&db, &cipher, days, Utc::now()).await?;
            println!("deleted {deleted} message bodies older than {days} days");
        }
    }
    Ok(())
}

async fn messages_cmd(action: MessageAction) -> Result<()> {
    let db = db::connect_from_env().await?;
    match action {
        MessageAction::List {
            id,
            recipient,
            channel,
            status,
            organization,
            from,
            to,
            limit,
            before,
            json,
        } => {
            let cipher = mild_notify::BodyCipher::from_env(&mild_notify::Env::process())?;
            let filter = trace::MessageFilter {
                message_id: id,
                organization_id: organization,
                recipient,
                channel: channel.map(Channel::from),
                status: status.map(Into::into),
                from: from.as_deref().map(|f| parse_time(f, false)).transpose()?,
                to: to.as_deref().map(|t| parse_time(t, true)).transpose()?,
                limit: Some(limit),
                before,
            };
            let found = trace::find_messages(&db, &cipher, &filter).await?;
            if json {
                let list: Vec<_> = found.iter().map(|m| m.to_json()).collect();
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                for m in &found {
                    println!(
                        "{}\t{}\t{}\t{}\t{}\t{}\tattempts {}",
                        m.id,
                        m.created_at.to_rfc3339(),
                        m.channel,
                        m.recipient,
                        m.kind,
                        m.final_status,
                        m.attempts
                    );
                }
            }
        }
        MessageAction::Trace { message_id, json } => {
            let Some(t) = trace::trace(&db, message_id).await? else {
                return Err(format!("no message {message_id}").into());
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&t.to_json())?);
            } else {
                let m = &t.message;
                println!("message  {}", m.id);
                println!("type     {} by {} to {}", m.kind, m.channel, m.recipient);
                println!("org/unit {} / {}", m.organization_id, m.unit_id);
                println!(
                    "status   {} (message: {})",
                    m.final_status,
                    trace::message_status_name(m.status)
                );
                println!(
                    "body     {}",
                    m.body_deleted_at.map_or(
                        "kept, encrypted (not shown)".to_owned(),
                        |t| format!("deleted by retention at {}", t.to_rfc3339())
                    )
                );
                println!();
                for e in &t.timeline {
                    println!("{}  {}", e.at.to_rfc3339(), e.event);
                }
                println!();
                for a in &t.attempts {
                    println!(
                        "attempt {}  {}  {}",
                        a.attempt.map_or("-".to_owned(), |n| n.to_string()),
                        a.provider,
                        trace::status_name(a.status)
                    );
                    if let Some(r) = &a.response {
                        println!("    response: {r}");
                    }
                    if let Some(e) = &a.error {
                        println!("    error:    {e}");
                    }
                }
            }
        }
        MessageAction::Replay { message_id } => match replay(&db, message_id).await? {
            mild_notify::ReplayOutcome::Enqueued => {
                println!("enqueued: {message_id} will be sent again")
            }
            mild_notify::ReplayOutcome::Suppressed { reason }
            | mild_notify::ReplayOutcome::OptedOut { reason } => {
                return Err(format!("not replayed, {reason}").into());
            }
        },
    }
    Ok(())
}
