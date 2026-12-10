//! The `mild-notify` management commands, run as a separate process against
//! the test database (as an operator would run them next to the servers).

mod common;

use std::process::Output;

use common::{TestDb, test_db};
use uuid::Uuid;

/// The CLI needs a database another process can open: the test database,
/// or a SQLite file when the tests use SQLite in memory.
fn url_for(db: &TestDb) -> String {
    if db.url.contains(":memory:") {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-tests");
        std::fs::create_dir_all(&dir).unwrap();
        format!("sqlite:{}/{}.db?mode=rwc", dir.display(), Uuid::now_v7())
    } else {
        db.url.clone()
    }
}

async fn cli(url: &str, args: &[&str]) -> Output {
    let (url, args): (String, Vec<String>) =
        (url.to_owned(), args.iter().map(|a| a.to_string()).collect());
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_mild-notify"))
            .args(&args)
            .env("DATABASE_URL", url)
            // Like the servers' environment (retention, message search).
            .env("MILD_ENCRYPTION_KEY", common::TEST_ENCRYPTION_KEY)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).trim().to_owned()
}

#[tokio::test]
async fn manage_suppressions_and_cors_origins() {
    let db = test_db().await;
    let url = url_for(&db);

    let o = cli(&url, &["migrate"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "migrations up to date");

    // Suppressions.
    let o = cli(
        &url,
        &[
            "suppressions",
            "add",
            "email",
            "Ada <ADA@Example.com>",
            "--detail",
            "asked to stop",
        ],
    )
    .await;
    assert_eq!(
        (o.status.success(), stdout(&o)),
        (true, "suppressed".into()),
        "{}",
        stderr(&o)
    );
    let o = cli(&url, &["suppressions", "add", "email", "ada@example.com"]).await;
    assert_eq!(stdout(&o), "already suppressed");
    let o = cli(&url, &["suppressions", "list", "--channel", "email"]).await;
    let line = stdout(&o);
    let fields: Vec<&str> = line.split('\t').collect();
    assert_eq!(
        fields[..4],
        ["email", "ada@example.com", "manual", "cli"],
        "{line}"
    );
    assert_eq!(fields[5], "asked to stop");
    let o = cli(&url, &["suppressions", "add", "email", "not an address"]).await;
    assert!(!o.status.success());
    assert_eq!(
        stderr(&o),
        "mild-notify: \"not an address\" is not a valid email address"
    );

    let o = cli(
        &url,
        &["suppressions", "remove", "email", "ada@example.com"],
    )
    .await;
    assert_eq!(stdout(&o), "removed: ada@example.com will be sent to again");
    let o = cli(
        &url,
        &["suppressions", "remove", "email", "ada@example.com"],
    )
    .await;
    assert!(!o.status.success());
    assert_eq!(
        stderr(&o),
        "mild-notify: ada@example.com is not on the email suppression list"
    );
    assert_eq!(stdout(&cli(&url, &["suppressions", "list"]).await), "");

    // CORS origins.
    let org = Uuid::now_v7().to_string();
    let o = cli(
        &url,
        &[
            "cors",
            "add",
            "https://App.Client.example/",
            "--organization",
            &org,
            "--note",
            "client web app",
        ],
    )
    .await;
    assert_eq!(stdout(&o), "allowed", "{}", stderr(&o));
    let o = cli(&url, &["cors", "list"]).await;
    assert_eq!(
        stdout(&o),
        format!("https://app.client.example\t{org}\tclient web app")
    );
    let o = cli(&url, &["cors", "add", "app.client.example"]).await;
    assert!(!o.status.success());
    assert_eq!(
        stderr(&o),
        "mild-notify: \"app.client.example\" is not an origin like https://app.example.com"
    );
    let o = cli(&url, &["cors", "remove", "https://app.client.example"]).await;
    assert_eq!(stdout(&o), "removed");
    assert_eq!(stdout(&cli(&url, &["cors", "list"]).await), "");

    db.cleanup().await;
}

#[tokio::test]
async fn settings_retention_and_replay_commands() {
    let db = test_db().await;
    let url = url_for(&db);
    assert!(cli(&url, &["migrate"]).await.status.success());

    // Settings.
    let o = cli(
        &url,
        &["settings", "set", "providers.email", "resend, smtp"],
    )
    .await;
    assert_eq!(
        stdout(&o),
        "providers.email = resend,smtp",
        "{}",
        stderr(&o)
    );
    assert_eq!(
        stdout(&cli(&url, &["settings", "get", "providers.email"]).await),
        "resend,smtp"
    );
    assert_eq!(
        stdout(&cli(&url, &["settings", "get", "retention.days"]).await),
        "30 (default)"
    );
    let list = stdout(&cli(&url, &["settings", "list"]).await);
    assert!(
        list.contains("providers.email\tresend,smtp\temail providers in priority order"),
        "{list}"
    );
    assert!(list.contains("retention.days\t30 (default)\t"), "{list}");
    let o = cli(&url, &["settings", "set", "retention.days", "zero"]).await;
    assert!(!o.status.success());
    assert_eq!(
        stderr(&o),
        "mild-notify: retention.days: expected a whole number of at least 1"
    );
    let o = cli(&url, &["settings", "set", "RESEND_API_KEY", "re_x"]).await;
    assert!(
        stderr(&o).contains("unknown setting \"RESEND_API_KEY\""),
        "secrets stay in the environment"
    );
    assert_eq!(
        stdout(&cli(&url, &["settings", "unset", "providers.email"]).await),
        "unset: back to the default"
    );

    // A failed message, replayed.
    let conn = mild_notify::db::connect(&url).await.unwrap();
    let id = mild_notify::send(
        &conn,
        common::cipher(),
        mild_notify::Notification::new(
            Uuid::now_v7(),
            Uuid::now_v7(),
            mild_notify::Channel::Email,
            "welcome",
            "ada@example.com",
            "cli",
        )
        .variables(serde_json::json!({ "name": "Ada" })),
    )
    .await
    .unwrap()
    .message_id();
    let o = cli(&url, &["messages", "replay", &id.to_string()]).await;
    assert!(!o.status.success());
    assert!(
        stderr(&o)
            .ends_with("is Pending; only failed, suppressed or opted-out messages can be replayed"),
        "{}",
        stderr(&o)
    );
    use mild_notify::entity::{message, outbox};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
    outbox::Entity::delete_many().exec(&conn).await.unwrap();
    message::Entity::update_many()
        .col_expr(
            message::Column::Status,
            Expr::value(mild_notify::MessageStatus::Failed),
        )
        .filter(message::Column::Id.eq(id))
        .exec(&conn)
        .await
        .unwrap();
    let o = cli(&url, &["messages", "replay", &id.to_string()]).await;
    assert_eq!(
        stdout(&o),
        format!("enqueued: {id} will be sent again"),
        "{}",
        stderr(&o)
    );

    // Finding and tracing it.
    let o = cli(
        &url,
        &[
            "messages",
            "list",
            "--recipient",
            "ADA@example.com",
            "--from",
            "2020-01-01",
            "--to",
            "2099-12-31",
        ],
    )
    .await;
    let line = stdout(&o);
    assert!(line.starts_with(&id.to_string()), "{line} {}", stderr(&o));
    assert!(
        line.contains("\temail\ta***@e***.com\twelcome\tpending\tattempts 0"),
        "{line}"
    );
    let o = cli(&url, &["messages", "list", "--to", "2020-01-01"]).await;
    assert_eq!(stdout(&o), "");
    let o = cli(&url, &["messages", "list", "--from", "yesterday"]).await;
    assert!(stderr(&o).contains("is not a date"), "{}", stderr(&o));
    let o = cli(&url, &["messages", "trace", &id.to_string(), "--json"]).await;
    let trace: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(trace["message"]["final_status"], "pending");
    assert!(!stdout(&o).contains("\"name\""), "no body in the trace");
    let o = cli(&url, &["messages", "trace", &id.to_string()]).await;
    assert!(
        stdout(&o).contains("final status: pending"),
        "{}",
        stdout(&o)
    );

    // Retention (nothing old enough here).
    let o = cli(&url, &["retention", "run", "--days", "30"]).await;
    assert_eq!(stdout(&o), "deleted 0 message bodies older than 30 days");
    conn.close().await.unwrap();
    db.cleanup().await;
}
