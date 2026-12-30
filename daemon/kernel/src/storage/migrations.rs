//! The append-only schema migrations and the connection pragmas.

use std::path::Path;

use chrono::Utc;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::clock::digest_hex;
use crate::error::DaemonError;

/// Append-only migrations: never rewrite a shipped entry, add a new numbered file instead.
const MIGRATIONS: &[(i64, &str)] = &[(1, include_str!("../../migrations/0001_init.sql"))];

/// The newest schema version this binary ships; a database recording anything newer fails closed.
pub const LATEST_SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// Above the distinct statements a connection cycles through, so hot ones are never prepared again.
pub(super) const STATEMENT_CACHE: usize = 128;

pub(super) fn configure(conn: &Connection) -> Result<(), DaemonError> {
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DaemonError::Invalid(format!(
            "SQLite refused WAL journal mode ({mode})"
        )));
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(())
}

/// Refuses a database that is not Akort's or that this binary cannot read, leaving its file unchanged.
pub(super) fn refuse_foreign_schema(conn: &Connection) -> Result<(), DaemonError> {
    refuse_unless_shipped(conn, MIGRATIONS)
}

/// Applies the shipped migrations a database does not have yet, once its recorded ones are checked.
pub fn migrate_schema(conn: &mut Connection) -> Result<(), DaemonError> {
    apply(conn, MIGRATIONS)
}

fn refuse_unless_shipped(conn: &Connection, migrations: &[(i64, &str)]) -> Result<(), DaemonError> {
    let path = conn.path().unwrap_or_default();
    // Closing the last connection folds a WAL left by a crash into the file, which a refusal must not do.
    let leftover_wal = !path.is_empty() && Path::new(&format!("{path}-wal")).try_exists()?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, leftover_wal)?;
    check_recorded(conn, path, migrations)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok(())
}

fn check_recorded(
    conn: &Connection,
    path: &str,
    migrations: &[(i64, &str)],
) -> Result<(), DaemonError> {
    let (versioned, populated): (bool, bool) = conn.query_row(
        r"SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'),
                 EXISTS (SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite\_%' ESCAPE '\'
                         AND NOT (type = 'table' AND name = 'schema_migrations'))",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let newest: Option<i64> = if versioned {
        conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })?
    } else {
        None
    };
    let Some(newest) = newest else {
        if populated {
            return Err(DaemonError::Invalid(format!(
                "{path} is not an Akort database: it has content but records no schema version"
            )));
        }
        return Ok(());
    };
    for (version, sql) in migrations {
        let shipped = digest_hex(&[sql.as_bytes()]);
        match recorded_checksum(conn, *version)? {
            Some(recorded) if recorded == shipped => {}
            recorded if *version == 1 => {
                tracing::warn!(
                    path,
                    ?recorded,
                    shipped,
                    "refusing an incompatible database"
                );
                return Err(DaemonError::Invalid(format!(
                    "{path} was made by an incompatible pre-release Akort, or is not an Akort database; reset the local Akort state directory that holds it to start fresh"
                )));
            }
            Some(recorded) => {
                return Err(DaemonError::MigrationChecksum {
                    version: *version,
                    recorded,
                    shipped,
                });
            }
            None => {}
        }
    }
    let latest = migrations.last().map_or(0, |(version, _)| *version);
    if newest > latest {
        return Err(DaemonError::Invalid(format!(
            "database schema version {newest} is newer than this akortd supports ({latest}); refusing to open a forward-migrated database"
        )));
    }
    Ok(())
}

fn recorded_checksum(conn: &Connection, version: i64) -> Result<Option<String>, DaemonError> {
    Ok(conn
        .query_row(
            "SELECT checksum FROM schema_migrations WHERE version = ?1",
            params![version],
            |row| row.get(0),
        )
        .optional()?)
}

fn apply(conn: &mut Connection, migrations: &[(i64, &str)]) -> Result<(), DaemonError> {
    refuse_unless_shipped(conn, migrations)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at TEXT NOT NULL)",
    )?;
    for (version, sql) in migrations {
        if recorded_checksum(conn, *version)?.is_some() {
            continue;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, ?2, ?3)",
            params![
                version,
                digest_hex(&[sql.as_bytes()]),
                Utc::now().to_rfc3339()
            ],
        )?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: (i64, &str) = (1, "CREATE TABLE a (x INTEGER);");
    const SECOND: (i64, &str) = (
        2,
        "ALTER TABLE a ADD COLUMN y INTEGER; INSERT INTO a VALUES (1, 2);",
    );

    fn versions(conn: &Connection) -> Vec<(i64, String)> {
        conn.prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    fn recorded(migrations: &[(i64, &str)]) -> Vec<(i64, String)> {
        migrations
            .iter()
            .map(|(version, sql)| (*version, digest_hex(&[sql.as_bytes()])))
            .collect()
    }

    fn rows(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM a", [], |row| row.get(0))
            .expect("count")
    }

    #[test]
    fn migrations_apply_in_order_and_only_once() {
        let mut conn = Connection::open_in_memory().expect("open");
        apply(&mut conn, &[FIRST]).expect("version 1");
        assert_eq!(versions(&conn), recorded(&[FIRST]));
        for _ in 0..2 {
            apply(&mut conn, &[FIRST, SECOND]).expect("version 2");
            assert_eq!(versions(&conn), recorded(&[FIRST, SECOND]));
            assert_eq!(rows(&conn), 1);
        }
        let mut fresh = Connection::open_in_memory().expect("open");
        apply(&mut fresh, &[FIRST, SECOND]).expect("both at once");
        assert_eq!(versions(&fresh), versions(&conn));
        assert_eq!(rows(&fresh), 1);
    }

    #[test]
    fn a_changed_later_migration_is_a_checksum_mismatch() {
        let mut conn = Connection::open_in_memory().expect("open");
        apply(&mut conn, &[FIRST, SECOND]).expect("both");
        conn.execute(
            "INSERT INTO schema_migrations VALUES (3, 'later', 'then')",
            [],
        )
        .expect("a newer version");
        let changed = (2, "CREATE TABLE b (x INTEGER);");
        let error = apply(&mut conn, &[FIRST, changed]).expect_err("changed");
        let DaemonError::MigrationChecksum {
            version,
            recorded: found,
            shipped,
        } = error
        else {
            panic!("{error}");
        };
        assert_eq!(version, 2);
        assert_eq!((2, found), recorded(&[SECOND])[0]);
        assert_eq!((2, shipped), recorded(&[changed])[0]);
    }

    #[test]
    fn a_failing_later_migration_leaves_the_earlier_one_intact() {
        let mut conn = Connection::open_in_memory().expect("open");
        let failing = (
            2,
            "INSERT INTO a VALUES (1); CREATE TABLE b (x INTEGER); INSERT INTO missing VALUES (1);",
        );
        apply(&mut conn, &[FIRST, failing]).expect_err("fails");
        assert_eq!(versions(&conn), recorded(&[FIRST]));
        assert_eq!(rows(&conn), 0);
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'b'",
                [],
                |row| row.get(0),
            )
            .expect("tables");
        assert_eq!(tables, 0);
        apply(&mut conn, &[FIRST, SECOND]).expect("a corrected version 2");
        assert_eq!(rows(&conn), 1);
    }
}
