//! The append-only schema migrations and the connection pragmas.

use std::io::ErrorKind;
use std::path::Path;

use chrono::Utc;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::open::DATABASE_FILE;
use crate::clock::digest_hex;
use crate::error::DaemonError;
use crate::fsutil::strip_windows_verbatim;

/// Append-only migrations: never rewrite a shipped entry, add a new numbered file instead.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../../migrations/0001_init.sql")),
    (2, include_str!("../../migrations/0002_resource_limits.sql")),
    (
        3,
        include_str!("../../migrations/0003_projects_and_imports.sql"),
    ),
];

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

/// Refuses a state directory whose database is not Akort's or that this binary cannot read, changing neither it nor its WAL.
pub fn refuse_foreign_database(state_dir: &Path) -> Result<(), DaemonError> {
    let database = state_dir.join(DATABASE_FILE);
    if file_len(&database)?.unwrap_or(0) == 0 {
        return Ok(());
    }
    let beside = |suffix: &str| file_len(&state_dir.join(format!("{DATABASE_FILE}{suffix}")));
    let committed_wal = beside("-wal")?.is_some_and(|len| len > 0);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if committed_wal || beside("-journal")?.is_some() {
        Connection::open_with_flags(&database, flags)?
    } else {
        // Any other open of a WAL-mode file creates its sidecars.
        let uri = immutable_uri(&database)?;
        Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?
    };
    refuse_unless_shipped(&conn, MIGRATIONS)
}

fn file_len(path: &Path) -> Result<Option<u64>, DaemonError> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// SQLite decodes `%XX` to raw bytes, so a path that is not UTF-8 survives.
fn immutable_uri(path: &Path) -> Result<String, DaemonError> {
    let path = strip_windows_verbatim(&std::path::absolute(path)?);
    let mut uri = String::from("file://");
    if cfg!(windows) {
        uri.push('/');
    }
    for &byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'\\' if cfg!(windows) => uri.push('/'),
            b'/' | b'.' | b'-' | b'_' | b':' => uri.push(byte.into()),
            _ if byte.is_ascii_alphanumeric() => uri.push(byte.into()),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    Ok(uri)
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
    let recorded = versioned
        && conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM schema_migrations)",
            [],
            |row| row.get(0),
        )?;
    if !recorded {
        if populated {
            return Err(DaemonError::Invalid(format!(
                "{path} is not an Akort database: it has content but records no schema version"
            )));
        }
        return Ok(());
    }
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
    let newest: i64 = conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
        row.get(0)
    })?;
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

    /// The checksum of `0001_init.sql` at commit ee065385, the last with schema 2.
    const SCHEMA_2_FIRST_FILE: &str = "a6d8e1c06c594de1";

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
    fn the_probe_reads_a_path_with_uri_characters_and_leaves_the_directory_alone() {
        let dir = std::env::temp_dir().join(format!("akort probe %41#ü-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("dir");
        let conn = Connection::open(dir.join(DATABASE_FILE)).expect("open");
        configure(&conn).expect("wal mode");
        conn.execute_batch(FIRST.1)
            .expect("another program's table");
        drop(conn);
        let error = refuse_foreign_database(&dir)
            .expect_err("foreign")
            .to_string();
        let files = std::fs::read_dir(&dir).expect("list").count();
        std::fs::remove_dir_all(&dir).expect("remove");
        assert!(error.contains("not an Akort database"), "{error}");
        assert_eq!(files, 1, "no sidecar");
    }

    #[test]
    fn a_wal_left_by_a_crash_is_read_but_not_folded_in() {
        let dir = std::env::temp_dir().join(format!("akort-probe-wal-{}", uuid::Uuid::now_v7()));
        let (live, crashed) = (dir.join("live"), dir.join("crashed"));
        for dir in [&live, &crashed] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let conn = Connection::open(live.join(DATABASE_FILE)).expect("open");
        configure(&conn).expect("wal mode");
        conn.execute_batch(FIRST.1).expect("only in the wal");
        let names = [DATABASE_FILE.to_owned(), format!("{DATABASE_FILE}-wal")];
        for name in &names {
            std::fs::copy(live.join(name), crashed.join(name)).expect("copy");
        }
        let read = || {
            names
                .clone()
                .map(|name| std::fs::read(crashed.join(name)).expect("read"))
        };
        let before = read();
        let probed = refuse_foreign_database(&crashed)
            .expect_err("foreign")
            .to_string();
        let raw =
            Connection::open(crashed.join(DATABASE_FILE)).map(|mut conn| migrate_schema(&mut conn));
        let after = read();
        drop(conn);
        std::fs::remove_dir_all(&dir).expect("remove");
        assert!(probed.contains("not an Akort database"), "{probed}");
        assert_eq!(raw.expect("open").expect_err("foreign").to_string(), probed);
        assert!(before == after, "the database or its WAL changed");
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

    #[test]
    fn a_schema_2_database_is_refused_with_the_reset_text() {
        let mut conn = Connection::open_in_memory().expect("open");
        apply(&mut conn, &MIGRATIONS[..2]).expect("two files");
        conn.execute(
            "UPDATE schema_migrations SET checksum = ?1 WHERE version = 1",
            [SCHEMA_2_FIRST_FILE],
        )
        .expect("the predecessor's record");
        let before = versions(&conn);
        assert_eq!(before.len(), 2);
        let error = migrate_schema(&mut conn).expect_err("refused").to_string();
        assert!(
            error.contains("reset the local Akort state directory"),
            "{error}"
        );
        assert_eq!(versions(&conn), before, "nothing was applied");
    }

    #[test]
    fn resource_scopes_and_memory_limit_checks_are_enforced() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_schema(&mut conn).expect("migrate");

        for valid in [
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, unit, boot_id, started_at)
             VALUES ('l-sess', 'session', 'proj-1', 'agent-1', 'akort-a1.scope', 'boot-1', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, command_index, unit, started_at)
             VALUES ('l-ver', 'verify', 'proj-1', 'att-1', 1, 0, 'akort-v1.scope', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, started_at)
             VALUES ('l-inproc', 'in_process', '', 'agent-1', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, started_at, ended_at)
             VALUES ('l-unp', 'unplaced', '', 'agent-2', '2027-01-01T00:00:00Z', '2027-01-01T00:01:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, command_index, boot_id, started_at)
             VALUES ('l-unp-ver', 'unplaced', 'proj-1', 'att-2', 2, 1, 'boot-2', '2027-01-01T00:00:00Z')",
        ] {
            conn.execute(valid, []).unwrap_or_else(|e| panic!("{valid}: {e}"));
        }

        for invalid in [
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, unit, started_at)
             VALUES ('b-kind', 'other', 'proj-1', 'agent-1', 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, started_at)
             VALUES ('b-sess-no-unit', 'session', 'proj-1', 'agent-1', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, unit, started_at)
             VALUES ('b-sess-empty-proj', 'session', '', 'agent-1', 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, command_index, unit, started_at)
             VALUES ('b-ver-empty-proj', 'verify', '', 'att-1', 1, 0, 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, unit, started_at)
             VALUES ('b-ver-no-idx', 'verify', 'proj-1', 'att-1', 1, 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, attempt_id, generation, command_index, unit, started_at)
             VALUES ('b-ver-with-agent', 'verify', 'proj-1', 'a1', 'att-1', 1, 0, 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, command_index, started_at)
             VALUES ('b-ver-no-unit', 'verify', 'proj-1', 'att-1', 1, 0, '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, unit, started_at)
             VALUES ('b-unp-with-unit', 'unplaced', '', 'agent-1', 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, unit, started_at)
             VALUES ('b-inproc-with-unit', 'in_process', '', 'agent-1', 'u', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, started_at)
             VALUES ('b-unp-no-agent', 'unplaced', '', '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, attempt_id, generation, command_index, started_at)
             VALUES ('b-unp-both', 'unplaced', 'proj-1', 'a1', 'att-1', 1, 0, '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, started_at)
             VALUES ('b-unp-partial-ver', 'unplaced', 'proj-1', 'att-1', 1, '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, command_index, started_at)
             VALUES ('b-inproc-ver', 'in_process', 'proj-1', 'att-1', 1, 0, '2027-01-01T00:00:00Z')",
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, unit, boot_id, started_at)
             VALUES ('b-empty-boot', 'session', 'proj-1', 'agent-1', 'u', '', '2027-01-01T00:00:00Z')",
            "INSERT INTO project_settings (project_id, memory_max_mib, updated_at) VALUES ('p-neg', -1, 'now')",
            "INSERT INTO project_settings (project_id, memory_max_mib, updated_at) VALUES ('p-big', 4294967296, 'now')",
            "INSERT INTO project_settings (project_id, memory_high_mib, updated_at) VALUES ('p-hneg', -1, 'now')",
            "INSERT INTO project_settings (project_id, memory_high_mib, updated_at) VALUES ('p-hbig', 4294967296, 'now')",
        ] {
            assert!(conn.execute(invalid, []).is_err(), "expected failure: {invalid}");
        }
    }
}
