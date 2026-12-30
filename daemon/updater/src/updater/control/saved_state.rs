//! Reads the committed updater state through its own read-only connection.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use super::{PersistedUpdateState, UPDATER_STATE_META_KEY, read_persisted_state};
use crate::error::DaemonError;
use crate::storage::DATABASE_FILE;

#[doc(hidden)]
pub fn read_committed_state_from_path(db_path: &Path) -> Result<PersistedUpdateState, DaemonError> {
    read_persisted_state(&open_read_only(db_path)?)
}

fn open_read_only(db_path: &Path) -> Result<Connection, DaemonError> {
    Ok(Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

/// Why the saved updater state does not decode, never quoting it; `None` when it does, and SQL errors pass through.
pub(crate) fn saved_state_defect(sql: &Connection) -> Result<Option<String>, DaemonError> {
    match read_persisted_state(sql) {
        Ok(_) => Ok(None),
        Err(DaemonError::Json(error)) => Ok(Some(format!(
            "{UPDATER_STATE_META_KEY}: malformed JSON ({:?}) at line {} column {}",
            error.classify(),
            error.line(),
            error.column()
        ))),
        Err(error) => Err(error),
    }
}

/// The preflight's check that the saved updater state decodes.
pub fn check_saved_state(state_dir: &Path) -> Result<(), DaemonError> {
    match saved_state_defect(&open_read_only(&state_dir.join(DATABASE_FILE))?)? {
        Some(defect) => Err(DaemonError::Corrupt(defect)),
        None => Ok(()),
    }
}
