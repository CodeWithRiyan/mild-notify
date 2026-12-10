//! Helpers for migrations that rebuild tables. Released migrations depend on
//! this behavior, so change it only in a backwards-compatible way.

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement};

pub(crate) async fn exec(db: &impl ConnectionTrait, sql: &str) -> Result<(), DbErr> {
    db.execute_unprepared(sql).await.map(|_| ())
}

pub(crate) async fn exec_stmt<S: sea_orm::StatementBuilder>(
    db: &impl ConnectionTrait,
    stmt: &S,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    db.execute(backend.build(stmt)).await.map(|_| ())
}

/// A table created under a temporary name and then renamed keeps PostgreSQL's
/// generated constraint names (`<temporary>_pkey`, ...). Rename them to what
/// a table created under its final name would have, so every database ends up
/// with the same constraint names. `constraints`: (table, old name, new name).
pub(crate) async fn rename_pg_constraints(
    db: &impl ConnectionTrait,
    constraints: &[(&str, &str, &str)],
) -> Result<(), DbErr> {
    if db.get_database_backend() != DatabaseBackend::Postgres {
        return Ok(());
    }
    for (table, from, to) in constraints {
        exec(
            db,
            &format!(r#"ALTER TABLE "{table}" RENAME CONSTRAINT "{from}" TO "{to}""#),
        )
        .await?;
    }
    Ok(())
}

/// SQLite: fails if any foreign key points at a missing row. Run before
/// committing a rebuild that had foreign key enforcement switched off.
pub(crate) async fn sqlite_foreign_key_check(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    let rows = db
        .query_all(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await?;
    if rows.is_empty() {
        Ok(())
    } else {
        Err(DbErr::Migration(format!(
            "foreign_key_check found {} broken reference(s)",
            rows.len()
        )))
    }
}

/// SQLite: whether foreign keys are enforced on this connection.
pub(crate) async fn sqlite_foreign_keys_enabled(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await?
        .ok_or_else(|| DbErr::Migration("PRAGMA foreign_keys returned nothing".into()))?;
    Ok(row.try_get_by_index::<i32>(0)? != 0)
}
