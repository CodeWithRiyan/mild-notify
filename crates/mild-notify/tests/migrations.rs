//! Migrations run up and down on the database in `MILD_TEST_DATABASE_URL`
//! (in-memory SQLite by default, PostgreSQL in the second `ci.sh` run).

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{TestDb, test_db};
use mild_notify::entity::{delivery, message, outbox};
use mild_notify::migration::{MIGRATION_TABLE, Migrator, TABLE_PREFIX};
use mild_notify::{Channel, DeliveryStatus, MessageStatus};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, Statement,
};
use sea_orm_migration::MigratorTrait;
use sea_orm_migration::sea_query::{Alias, Query, SimpleExpr};
use uuid::Uuid;

const MIGRATIONS: usize = 18;
const ALL_TABLES: [&str; 11] = [
    "notify_cors_origins",
    "notify_deliveries",
    "notify_inbox",
    "notify_message_events",
    "notify_messages",
    MIGRATION_TABLE,
    "notify_outbox",
    "notify_preferences",
    "notify_quiet_hours",
    "notify_settings",
    "notify_suppressions",
];
/// The tables after migrations 14-17 (before message events).
const BEFORE_EVENTS: [&str; 10] = [
    "notify_cors_origins",
    "notify_deliveries",
    "notify_inbox",
    "notify_messages",
    MIGRATION_TABLE,
    "notify_outbox",
    "notify_preferences",
    "notify_quiet_hours",
    "notify_settings",
    "notify_suppressions",
];
/// The tables after migration 10 (before settings and preferences).
const TABLES_AT_10: [&str; 7] = [
    "notify_cors_origins",
    "notify_deliveries",
    "notify_inbox",
    "notify_messages",
    MIGRATION_TABLE,
    "notify_outbox",
    "notify_suppressions",
];
/// The tables after migrations 3-7 (before the inbox).
const TABLES_BEFORE_INBOX: [&str; 4] = [
    "notify_deliveries",
    "notify_messages",
    MIGRATION_TABLE,
    "notify_outbox",
];

const ORG: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);
const UNIT: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002);

async fn count(db: &TestDb, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) AS n FROM {table}");
    db.query_one(Statement::from_string(db.backend(), sql))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "n")
        .unwrap()
}

/// Inserts a row with raw column names (for schemas older than the entities).
async fn insert_raw(db: &TestDb, table: &str, cols: &[&str], values: Vec<SimpleExpr>) {
    let stmt = Query::insert()
        .into_table(Alias::new(table))
        .columns(cols.iter().map(|c| Alias::new(*c)))
        .values_panic(values)
        .to_owned();
    db.execute(db.backend().build(&stmt))
        .await
        .unwrap_or_else(|e| panic!("insert into {table}: {e}"));
}

/// `base` plus `more`, sorted like `table_names()`.
fn with(base: &[&'static str], more: &[&'static str]) -> Vec<&'static str> {
    let mut v: Vec<&str> = base.iter().chain(more).copied().collect();
    v.sort();
    v
}

async fn applied(db: &TestDb) -> usize {
    Migrator::get_applied_migrations(&db.conn)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn up_then_down_creates_and_removes_every_table() {
    let db = test_db().await;
    assert!(
        db.table_names().await.is_empty(),
        "test database starts empty"
    );

    Migrator::up(&db.conn, None).await.unwrap();
    assert_eq!(db.table_names().await, ALL_TABLES);
    assert!(
        Migrator::get_pending_migrations(&db.conn)
            .await
            .unwrap()
            .is_empty()
    );

    Migrator::down(&db.conn, None).await.unwrap();
    // Only the (now empty) bookkeeping table is left.
    assert_eq!(db.table_names().await, [MIGRATION_TABLE]);
    assert_eq!(
        Migrator::get_pending_migrations(&db.conn)
            .await
            .unwrap()
            .len(),
        MIGRATIONS
    );

    // And the schema can be built again after a full rollback.
    Migrator::up(&db.conn, None).await.unwrap();
    assert_eq!(db.table_names().await, ALL_TABLES);

    db.cleanup().await;
}

#[tokio::test]
async fn each_migration_steps_up_and_down() {
    let db = test_db().await;
    let after_step = [
        vec!["notify_messages", MIGRATION_TABLE],
        vec!["notify_messages", MIGRATION_TABLE, "notify_outbox"],
        TABLES_BEFORE_INBOX.to_vec(),
        TABLES_BEFORE_INBOX.to_vec(),
        TABLES_BEFORE_INBOX.to_vec(),
        TABLES_BEFORE_INBOX.to_vec(),
        TABLES_BEFORE_INBOX.to_vec(),
        vec![
            "notify_deliveries",
            "notify_inbox",
            "notify_messages",
            MIGRATION_TABLE,
            "notify_outbox",
        ],
        vec![
            "notify_deliveries",
            "notify_inbox",
            "notify_messages",
            MIGRATION_TABLE,
            "notify_outbox",
            "notify_suppressions",
        ],
        TABLES_AT_10.to_vec(),
        with(&TABLES_AT_10, &["notify_settings"]),
        with(&TABLES_AT_10, &["notify_settings"]),
        with(&TABLES_AT_10, &["notify_preferences", "notify_settings"]),
        BEFORE_EVENTS.to_vec(),
        BEFORE_EVENTS.to_vec(),
        BEFORE_EVENTS.to_vec(),
        BEFORE_EVENTS.to_vec(),
        ALL_TABLES.to_vec(),
    ];
    assert_eq!(after_step.len(), MIGRATIONS);

    for (i, expected) in after_step.iter().enumerate() {
        Migrator::up(&db.conn, Some(1)).await.unwrap();
        assert_eq!(&db.table_names().await, expected, "after up step {}", i + 1);
        assert_eq!(applied(&db).await, i + 1);
    }
    for (i, expected) in after_step.iter().enumerate().rev().skip(1) {
        Migrator::down(&db.conn, Some(1)).await.unwrap();
        assert_eq!(
            &db.table_names().await,
            expected,
            "after down to step {}",
            i + 1
        );
    }
    Migrator::down(&db.conn, Some(1)).await.unwrap();
    assert_eq!(db.table_names().await, [MIGRATION_TABLE]);

    db.cleanup().await;
}

#[tokio::test]
async fn every_table_has_the_notify_prefix() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();

    for table in db.table_names().await {
        assert!(
            table.starts_with(TABLE_PREFIX),
            "table {table} lacks the {TABLE_PREFIX} prefix"
        );
    }

    db.cleanup().await;
}

#[tokio::test]
async fn tables_have_the_expected_columns() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();

    let mut columns = Vec::new();
    for table in [
        "notify_messages",
        "notify_outbox",
        "notify_deliveries",
        "notify_inbox",
        "notify_suppressions",
        "notify_cors_origins",
        "notify_settings",
        "notify_preferences",
        "notify_quiet_hours",
    ] {
        let mut cols = db.column_names(table).await;
        cols.sort();
        columns.push(format!("{table}: {}", cols.join(", ")));
    }
    assert_eq!(
        columns,
        [
            "notify_messages: body, body_deleted_at, channel, created_at, id, idempotency_key, \
             locale, organization_id, recipient, recipient_hash, status, type, unit_id, \
             updated_at, user_id, variables",
            "notify_outbox: attempt, id, lease_token, lease_until, message_id, next_at",
            "notify_deliveries: attempt, created_at, delivered_at, error, error_at, id, \
             message_id, provider, provider_message_id, provider_response, read_at, status",
            "notify_inbox: created_at, id, message_id, read_at, user_id",
            "notify_suppressions: address, channel, detail, id, reason, source, suppressed_at",
            "notify_cors_origins: created_at, id, note, organization_id, origin",
            "notify_settings: key, updated_at, value",
            "notify_preferences: channel, enabled, id, type, updated_at, user_id",
            "notify_quiet_hours: ends_at, starts_at, time_zone, updated_at, user_id",
        ]
    );

    db.cleanup().await;
}

/// Over one connection every statement is reused from the connection's
/// cache. Up and down must still work when the same connection has seen the
/// tables in their other shape.
#[tokio::test]
async fn up_and_down_repeatedly_over_one_connection() {
    let db = test_db().await;
    if db.backend() != sea_orm::DatabaseBackend::Postgres {
        // SQLite already uses a single connection (and re-prepares
        // statements when the schema changes).
        return db.cleanup().await;
    }
    let mut options = sea_orm::ConnectOptions::new(db.url.clone());
    options.max_connections(1);
    let one = sea_orm::Database::connect(options).await.unwrap();
    for _ in 0..2 {
        Migrator::up(&one, None).await.unwrap();
        Migrator::down(&one, Some((MIGRATIONS - 3) as u32))
            .await
            .unwrap();
        Migrator::up(&one, None).await.unwrap();
        Migrator::down(&one, None).await.unwrap();
    }
    one.close().await.unwrap();
    db.cleanup().await;
}

/// Going down and up again must give exactly the schema the first run gave,
/// at every step. This catches a rebuild that forgets an index, a default
/// or a constraint name.
#[tokio::test]
async fn round_trips_rebuild_identical_schemas() {
    let db = test_db().await;
    let mut fingerprints = Vec::new();
    for _ in 0..MIGRATIONS {
        Migrator::up(&db.conn, Some(1)).await.unwrap();
        fingerprints.push(db.schema_fingerprint().await);
    }
    for step in (3..MIGRATIONS).rev() {
        // Down to `step` applied migrations, compare, then back up to the end.
        Migrator::down(&db.conn, Some((MIGRATIONS - step) as u32))
            .await
            .unwrap();
        assert_eq!(
            db.schema_fingerprint().await,
            fingerprints[step - 1],
            "schema after going down to step {step}"
        );
        Migrator::up(&db.conn, None).await.unwrap();
        assert_eq!(
            db.schema_fingerprint().await,
            fingerprints[MIGRATIONS - 1],
            "schema after going back up from step {step}"
        );
    }
    db.cleanup().await;
}

fn at(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_790_000_000 + secs, 0).unwrap()
}

/// Rows written under the original schema (migrations 1-3) survive the move
/// to UUIDs, and the move back.
#[tokio::test]
async fn existing_rows_are_converted_to_uuids_and_back() {
    let db = test_db().await;
    Migrator::up(&db.conn, Some(3)).await.unwrap();

    let msg_cols = [
        "id",
        "organization_id",
        "unit_id",
        "type",
        "recipient",
        "channel",
        "locale",
        "variables",
        "status",
        "created_at",
        "updated_at",
    ];
    for (id, recipient, secs) in [(1_i64, "ada@example.com", 10), (2, "+6281234567890", 20)] {
        insert_raw(
            &db,
            "notify_messages",
            &msg_cols,
            vec![
                id.into(),
                ORG.to_string().into(),
                UNIT.to_string().into(),
                "welcome".into(),
                recipient.into(),
                if id == 1 { "email" } else { "whatsapp" }.into(),
                "en".into(),
                serde_json::json!({ "name": format!("user {id}") }).into(),
                if id == 1 { "pending" } else { "sent" }.into(),
                at(secs).into(),
                at(secs).into(),
            ],
        )
        .await;
    }
    insert_raw(
        &db,
        "notify_outbox",
        &["id", "message_id", "attempt", "next_at"],
        vec![1_i64.into(), 1_i64.into(), 2.into(), at(100).into()],
    )
    .await;
    for (id, message_id, status) in [(1_i64, 1_i64, "failed"), (2, 2, "sent")] {
        insert_raw(
            &db,
            "notify_deliveries",
            &["id", "message_id", "provider", "status", "created_at"],
            vec![
                id.into(),
                message_id.into(),
                "file".into(),
                status.into(),
                at(30).into(),
            ],
        )
        .await;
    }

    // ---- up: bigint -> UUID, plus idempotency key and lease token ----
    Migrator::up(&db.conn, None).await.unwrap();

    let messages = message::Entity::find()
        .order_by_asc(message::Column::CreatedAt)
        .all(&db.conn)
        .await
        .unwrap();
    assert_eq!(messages.len(), 2);
    let (m1, m2) = (&messages[0], &messages[1]);
    assert_eq!(
        (m1.recipient.as_str(), m2.recipient.as_str()),
        ("ada@example.com", "+6281234567890")
    );
    for m in &messages {
        assert_eq!((m.organization_id, m.unit_id), (ORG, UNIT));
        assert_eq!(m.id.get_version_num(), 7);
        // The v7 timestamp is the row's creation time.
        let (secs, _) = m.id.get_timestamp().unwrap().to_unix();
        assert_eq!(secs as i64, m.created_at.timestamp());
        assert_eq!(m.idempotency_key, format!("legacy:{}", m.id));
    }
    assert_eq!(m1.channel, Channel::Email);
    assert_eq!(m2.status, MessageStatus::Sent);
    // Rows from before encryption keep their plaintext until the server
    // encrypts them (crypto::encrypt_plaintext_bodies).
    assert_eq!(m1.variables, Some(serde_json::json!({ "name": "user 1" })));
    assert_eq!(m1.body, None);

    let ob = outbox::Entity::find().one(&db.conn).await.unwrap().unwrap();
    assert_eq!((ob.message_id, ob.attempt, ob.next_at), (m1.id, 2, at(100)));
    assert_eq!((ob.lease_until, ob.lease_token), (None, None));

    let deliveries = delivery::Entity::find().all(&db.conn).await.unwrap();
    assert_eq!(deliveries.len(), 2);
    for d in &deliveries {
        let expected = if d.status == DeliveryStatus::Failed {
            m1.id
        } else {
            m2.id
        };
        assert_eq!(d.message_id, expected);
    }

    // ---- down to the original schema: UUID -> bigint ----
    Migrator::down(&db.conn, Some((MIGRATIONS - 3) as u32))
        .await
        .unwrap();
    assert_eq!(applied(&db).await, 3);

    let rows = db
        .query_all(Statement::from_string(
            db.backend(),
            "SELECT id, organization_id, recipient FROM notify_messages ORDER BY id",
        ))
        .await
        .unwrap();
    let got: Vec<(i64, String, String)> = rows
        .iter()
        .map(|r| {
            (
                r.try_get("", "id").unwrap(),
                r.try_get("", "organization_id").unwrap(),
                r.try_get("", "recipient").unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (1, ORG.to_string(), "ada@example.com".to_owned()),
            (2, ORG.to_string(), "+6281234567890".to_owned()),
        ]
    );
    let link = db
        .query_one(Statement::from_string(
            db.backend(),
            "SELECT m.recipient FROM notify_outbox o JOIN notify_messages m ON m.id = o.message_id",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        link.try_get::<String>("", "recipient").unwrap(),
        "ada@example.com"
    );
    assert_eq!(count(&db, "notify_deliveries").await, 2);

    // New rows continue after the converted ids.
    let stmt = Query::insert()
        .into_table(Alias::new("notify_messages"))
        .columns(msg_cols[1..].iter().map(|c| Alias::new(*c)))
        .values_panic([
            ORG.to_string().into(),
            UNIT.to_string().into(),
            "welcome".into(),
            "x@example.com".into(),
            "email".into(),
            "en".into(),
            serde_json::json!({}).into(),
            "pending".into(),
            at(40).into(),
            at(40).into(),
        ])
        .returning_col(Alias::new("id"))
        .to_owned();
    let row = db
        .query_one(db.backend().build(&stmt))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<i64>("", "id").unwrap(), 3);

    db.cleanup().await;
}

#[tokio::test]
async fn non_uuid_tenant_id_stops_the_migration_and_changes_nothing() {
    let db = test_db().await;
    Migrator::up(&db.conn, Some(3)).await.unwrap();
    let before = db.schema_fingerprint().await;
    insert_raw(
        &db,
        "notify_messages",
        &[
            "organization_id",
            "unit_id",
            "type",
            "recipient",
            "channel",
            "locale",
            "variables",
            "created_at",
            "updated_at",
        ],
        vec![
            "acme-corp".into(),
            UNIT.to_string().into(),
            "welcome".into(),
            "ada@example.com".into(),
            "email".into(),
            "en".into(),
            serde_json::json!({}).into(),
            at(0).into(),
            at(0).into(),
        ],
    )
    .await;

    let err = Migrator::up(&db.conn, None).await.unwrap_err().to_string();
    assert!(
        err.contains(r#"organization_id of message 1 is "acme-corp""#),
        "{err}"
    );
    assert_eq!(applied(&db).await, 3);
    assert_eq!(db.schema_fingerprint().await, before);
    assert_eq!(
        db.table_names().await,
        TABLES_BEFORE_INBOX,
        "no leftover *_new tables"
    );
    assert_eq!(count(&db, "notify_messages").await, 1);

    db.cleanup().await;
}

#[tokio::test]
async fn constraints_are_enforced_and_deletes_cascade() {
    let db = test_db().await;
    Migrator::up(&db.conn, None).await.unwrap();
    let now = Utc::now();

    let new_message = |key: &str| message::ActiveModel {
        id: Set(Uuid::now_v7()),
        organization_id: Set(ORG),
        unit_id: Set(UNIT),
        idempotency_key: Set(key.to_owned()),
        kind: Set("welcome".into()),
        recipient: Set("ada@example.com".into()),
        channel: Set(Channel::Email),
        locale: Set("en".into()),
        variables: Set(Some(serde_json::json!({ "name": "Ada" }))),
        status: Set(MessageStatus::Pending),
        created_at: Set(now),
        updated_at: Set(now),
        user_id: Set(None),
        body: Set(None),
        body_deleted_at: Set(None),
        recipient_hash: Set(None),
    };
    let outbox_for = |message_id: Uuid| outbox::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(message_id),
        attempt: Set(0),
        next_at: Set(now),
        lease_until: Set(None),
        lease_token: Set(None),
    };

    // No such message exists.
    assert!(
        outbox::Entity::insert(outbox_for(Uuid::now_v7()))
            .exec(&db.conn)
            .await
            .is_err()
    );

    let message = new_message("key-1");
    let message_id = message.id.clone().unwrap();
    message::Entity::insert(message)
        .exec(&db.conn)
        .await
        .unwrap();
    outbox::Entity::insert(outbox_for(message_id))
        .exec(&db.conn)
        .await
        .unwrap();

    // One outbox entry per message.
    assert!(
        outbox::Entity::insert(outbox_for(message_id))
            .exec(&db.conn)
            .await
            .is_err()
    );
    // One message per organization, channel and idempotency key.
    assert!(
        message::Entity::insert(new_message("key-1"))
            .exec(&db.conn)
            .await
            .is_err()
    );

    delivery::Entity::insert(delivery::ActiveModel {
        id: Set(Uuid::now_v7()),
        message_id: Set(message_id),
        provider: Set("smtp".into()),
        provider_message_id: Set(None),
        status: Set(DeliveryStatus::Sent),
        error: Set(None),
        error_at: Set(None),
        created_at: Set(now + Duration::seconds(1)),
        delivered_at: Set(None),
        read_at: Set(None),
        attempt: Set(None),
        provider_response: Set(None),
    })
    .exec(&db.conn)
    .await
    .unwrap();

    // Default values from the migrations.
    let row = db
        .query_one(Statement::from_string(
            db.backend(),
            "SELECT o.attempt FROM notify_outbox o",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<i32>("", "attempt").unwrap(), 0);

    message::Entity::delete_many()
        .filter(message::Column::Id.eq(message_id))
        .exec(&db.conn)
        .await
        .unwrap();
    assert_eq!(count(&db, "notify_outbox").await, 0);
    assert_eq!(count(&db, "notify_deliveries").await, 0);

    db.cleanup().await;
}
