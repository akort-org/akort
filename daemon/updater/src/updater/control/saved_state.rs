//! Reads the committed updater state through its own read-only connection.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use super::{PersistedUpdateState, UPDATER_STATE_META_KEY, read_persisted_state};
use crate::error::DaemonError;
use crate::storage::DATABASE_FILE;

#[doc(hidden)]
pub fn read_committed_state_from_path(db_path: &Path) -> Result<PersistedUpdateState, DaemonError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    read_persisted_state(&conn)
}

/// Fails unless the saved updater state decodes; the error never quotes it, because the preflight prints it.
pub fn check_saved_state(state_dir: &Path) -> Result<(), DaemonError> {
    match read_committed_state_from_path(&state_dir.join(DATABASE_FILE)) {
        Err(DaemonError::Json(error)) => Err(DaemonError::Corrupt(format!(
            "{UPDATER_STATE_META_KEY}: malformed JSON ({:?}) at line {} column {}",
            error.classify(),
            error.line(),
            error.column()
        ))),
        read => read.map(drop),
    }
}
