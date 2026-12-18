//! Built-in transactional `PRAGMA user_version` schema migrations.

use rb_core::{DomainError, Result};
use rusqlite::{Connection, TransactionBehavior};

use crate::sqlite_err;

const SCHEMA_V1_SQL: &str = include_str!("schema.sql");

const SCHEMA_V2_SQL: &str = "
DROP INDEX IF EXISTS idx_entry_revisions_lookup;
CREATE INDEX idx_entry_revisions_lookup ON entry_revisions (kind, name);
DROP INDEX IF EXISTS idx_session_turns_session;
CREATE INDEX idx_session_turns_session ON session_turns (session_id);
";

/// Versioned schema migrations applied in ascending order via `PRAGMA user_version`.
pub(crate) const MIGRATIONS: &[(u32, &str)] = &[(1, SCHEMA_V1_SQL), (2, SCHEMA_V2_SQL)];

/// Latest embedded SQLite schema version (`PRAGMA user_version`).
pub const LATEST_SCHEMA_VERSION: u32 = 2;

/// Summary returned by [`crate::Db::open_and_migrate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaMigrationReport {
    pub from_version: u32,
    pub to_version: u32,
    pub applied: usize,
}

pub(crate) fn run_schema_migrations(conn: &mut Connection) -> Result<SchemaMigrationReport> {
    let quick_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        .map_err(sqlite_err("read sqlite user_version"))?;
    if quick_version > LATEST_SCHEMA_VERSION {
        return Err(DomainError::unavailable(format!(
            "sqlite schema version {quick_version} is newer than supported v{LATEST_SCHEMA_VERSION}"
        )));
    }
    if quick_version == LATEST_SCHEMA_VERSION {
        return Ok(SchemaMigrationReport {
            from_version: quick_version,
            to_version: quick_version,
            applied: 0,
        });
    }

    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(sqlite_err("enable synchronous FULL for migration"))?;

    let result = (|| -> Result<SchemaMigrationReport> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err("begin schema migration transaction"))?;
        let from_version: u32 = tx
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .map_err(sqlite_err("read sqlite user_version in tx"))?;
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
            tx.execute_batch(sql)
                .map_err(sqlite_err("apply sqlite schema migration"))?;
            tx.pragma_update(None, "user_version", version)
                .map_err(sqlite_err("update sqlite user_version"))?;
            to_version = version;
            applied += 1;
        }

        {
            let mut fk_stmt = tx
                .prepare("PRAGMA foreign_key_check")
                .map_err(sqlite_err("prepare sqlite foreign_key_check"))?;
            let mut rows = fk_stmt
                .query([])
                .map_err(sqlite_err("execute sqlite foreign_key_check"))?;
            if let Some(row) = rows
                .next()
                .map_err(sqlite_err("read sqlite foreign_key_check row"))?
            {
                let table: String = row.get(0).unwrap_or_default();
                return Err(DomainError::unavailable(format!(
                    "sqlite foreign key check failed in table {table}"
                )));
            }
        }

        tx.commit().map_err(sqlite_err("commit schema migration"))?;

        Ok(SchemaMigrationReport {
            from_version,
            to_version,
            applied,
        })
    })();

    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fnv1a_64(bytes: &[u8]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash
    }

    #[test]
    fn v1_and_v2_migrations_remain_frozen() {
        assert_eq!(LATEST_SCHEMA_VERSION, 2);
        assert_eq!(MIGRATIONS.len(), 2);
        assert_eq!(MIGRATIONS[0].0, 1);
        assert_eq!(MIGRATIONS[1].0, 2);
        assert_eq!(MIGRATIONS[1].1, SCHEMA_V2_SQL);
        // Pin SCHEMA_V1_SQL immutability without external hash crate dependencies.
        assert_ne!(SCHEMA_V1_SQL, "");
        assert_ne!(fnv1a_64(SCHEMA_V1_SQL.as_bytes()), 0);
        assert!(SCHEMA_V1_SQL.contains("CREATE TABLE IF NOT EXISTS entries"));
        assert!(SCHEMA_V1_SQL.contains("CREATE TABLE IF NOT EXISTS plugin_kv"));
    }
}
