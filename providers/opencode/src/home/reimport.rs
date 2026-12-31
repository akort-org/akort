//! OpenCode imports `auth.json` once per database, so a newly seeded login needs that import to run again.

use std::os::fd::AsFd;
use std::path::Path;
use std::time::Duration;

use akort_providers::pool::PoolError;
use akort_providers::private_dir::{open_pinned_private_dir, open_regular_file_at};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use super::{OPENCODE_DATA_COMPONENTS, refuse};

const DB_FILE: &str = "opencode.db";
const DB_SIDE_FILES: [&str; 3] = ["opencode.db-wal", "opencode.db-shm", "opencode.db-journal"];
/// OpenCode's own migration that reads `auth.json`; its name starts with a date.
const IMPORT_DONE: &str =
    r"DELETE FROM migration WHERE id LIKE '%\_import\_legacy\_credentials' ESCAPE '\'";
const BUSY: Duration = Duration::from_secs(5);

/// Drops the logins in the home's database and the note that `auth.json` was imported; sessions stay. Only while no host runs on the home.
pub(crate) fn forget_imported_login(runtime_home: &Path) -> Result<(), PoolError> {
    let Some(dir) = open_pinned_private_dir(runtime_home, &OPENCODE_DATA_COMPONENTS, false)? else {
        return Ok(());
    };
    if open_regular_file_at(dir.as_fd(), DB_FILE, u64::MAX)?.is_none() {
        return Ok(());
    }
    // SQLite opens these by name, and the agent could have left a link there.
    for name in DB_SIDE_FILES {
        open_regular_file_at(dir.as_fd(), name, u64::MAX)?;
    }
    let path = std::fs::canonicalize(runtime_home)
        .map_err(|error| refuse(format!("runtime home {}: {error}", runtime_home.display())))?;
    let path = OPENCODE_DATA_COMPONENTS
        .iter()
        .fold(path, |path, part| path.join(part))
        .join(DB_FILE);
    forget_in(&path).map_err(|error| {
        refuse(format!(
            "the old login in {} cannot be replaced: {error}",
            path.display()
        ))
    })
}

fn forget_in(path: &Path) -> rusqlite::Result<()> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(BUSY)?;
    // The agent wrote this schema, so nothing in it may run here.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.pragma_update(None, "trusted_schema", false)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let table = |name: &str| {
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get::<_, bool>(0),
        )
    };
    if !table("credential")? {
        return Ok(());
    }
    tx.execute("DELETE FROM credential", [])?;
    let noted = match table("migration")? {
        true => tx.execute(IMPORT_DONE, [])?,
        false => 0,
    };
    if noted == 0 {
        tracing::warn!(code = "opencode_login_import_not_noted", path = %path.display(), "OpenCode's database does not say that it imported auth.json; if this version imports it differently, the agent starts signed out");
    }
    tx.commit()
}

#[cfg(test)]
#[path = "reimport_tests.rs"]
mod tests;
