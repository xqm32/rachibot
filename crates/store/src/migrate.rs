//! Built-in transactional `PRAGMA user_version` schema migrations.

use rb_core::{DomainError, Result};
use rusqlite::{Connection, TransactionBehavior};

use crate::sqlite_err;

const SCHEMA_V1_SQL: &str = include_str!("schema.sql");

/// Versioned schema migrations applied in ascending order via `PRAGMA user_version`.
pub(crate) const MIGRATIONS: &[(u32, &str)] = &[(1, SCHEMA_V1_SQL)];

/// Latest embedded SQLite schema version (`PRAGMA user_version`).
pub const LATEST_SCHEMA_VERSION: u32 = 1;

/// Summary returned by [`crate::Db::open_and_migrate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaMigrationReport {
    pub from_version: u32,
    pub to_version: u32,
    pub applied: usize,
}

pub(crate) fn run_schema_migrations(conn: &mut Connection) -> Result<SchemaMigrationReport> {
    let from_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        .map_err(sqlite_err("read sqlite user_version"))?;
    if from_version > LATEST_SCHEMA_VERSION {
        return Err(DomainError::unavailable(format!(
            "sqlite schema version {from_version} is newer than supported v{LATEST_SCHEMA_VERSION}"
        )));
    }
    let mut to_version = from_version;
    let mut applied = 0usize;
    for &(version, sql) in MIGRATIONS {
        if version <= to_version {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err("begin schema migration transaction"))?;
        tx.execute_batch(sql)
            .map_err(sqlite_err("apply sqlite schema migration"))?;
        tx.pragma_update(None, "user_version", version)
            .map_err(sqlite_err("update sqlite user_version"))?;
        tx.commit().map_err(sqlite_err("commit schema migration"))?;
        to_version = version;
        applied += 1;
    }
    Ok(SchemaMigrationReport {
        from_version,
        to_version,
        applied,
    })
}
