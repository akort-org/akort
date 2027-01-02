// SPDX-License-Identifier: AGPL-3.0-only

//! Reads T3 Code's databases where they are. Only SQLite opens them: on Unix, closing any other descriptor of a file drops the locks SQLite has on it.

mod read_only;
#[cfg(test)]
#[path = "open_tests.rs"]
mod tests;

use std::time::Duration;

use akort_import_format::ReadError;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, ffi};

use crate::dir::{Dir, Stamp};

/// For a T3 that recovers its database at this moment.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const SIDES: [&str; 3] = ["-wal", "-shm", "-journal"];

const CHANGED: ReadError = ReadError::SourceChanged("T3 Code wrote while it was read, try again");
const START_T3: ReadError = ReadError::Unreadable("Start T3 Code, then try again");
const UNREADABLE: ReadError = ReadError::Unreadable("T3 Code's database cannot be read");
const UNSAFE_DRIVE: ReadError =
    ReadError::Unreadable("T3's data is on a drive that Akort can't read safely");

/// The database and the three files SQLite keeps beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Files {
    db: Stamp,
    sides: [Option<Stamp>; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// T3 runs or was killed: SQLite's read transaction gives one state.
    Locked,
    /// T3 is closed: no lock holds, so no file may change.
    Immutable,
}

/// The only way to open a database of T3, and never for writing: a writable connection in this process would also let readers change `-shm`. Runs `read` in one transaction; `None` if there is no database, and nothing of the read if a file moved meanwhile.
pub(super) fn with_read<T>(
    dir: &Dir,
    name: &str,
    read: impl FnOnce(&Transaction<'_>) -> Result<T, ReadError>,
) -> Result<Option<T>, ReadError> {
    let Some(before) = look(dir, name)? else {
        return Ok(None);
    };
    let way = way(&before)?;
    if has_moved(dir, name, way, &before, false) {
        return Err(CHANGED);
    }
    #[cfg(test)]
    hooks::before_open();
    let outcome = query(dir, name, way, read);
    // A folder that is exchanged and put back within the read is not noticed.
    if has_moved(dir, name, way, &before, outcome.is_err()) {
        return Err(CHANGED);
    }
    outcome.map(Some)
}

fn look(dir: &Dir, name: &str) -> Result<Option<Files>, ReadError> {
    let Some(db) = dir.stamp(name).map_err(|_| UNREADABLE)? else {
        return Ok(None);
    };
    let mut sides = [None; 3];
    for (side, end) in sides.iter_mut().zip(SIDES) {
        *side = dir.stamp(&format!("{name}{end}")).map_err(|_| START_T3)?;
    }
    Ok(Some(Files { db, sides }))
}

fn way(files: &Files) -> Result<Way, ReadError> {
    match files.sides {
        // Only for a clear sentence: what SQLite would delete beside it, the layer keeps.
        _ if files.db.size == 0 => Err(START_T3),
        [Some(_), Some(_), None] => Ok(Way::Locked),
        [None, None, None] => Ok(Way::Immutable),
        [Some(wal), None, None] if wal.size == 0 => Ok(Way::Immutable),
        _ => Err(START_T3),
    }
}

/// SQLite finds the files by path, so the path must still lead to the folder and the database that were looked at.
fn has_moved(dir: &Dir, name: &str, way: Way, before: &Files, has_failed: bool) -> bool {
    let by_path = Dir::open(dir.real_path()).and_then(|dir| dir.stamp(name));
    let (Ok(Some(now)), Ok(Some(by_path))) = (look(dir, name), by_path) else {
        return true;
    };
    let id = |stamp: Stamp| (stamp.folder, stamp.file);
    let has_other_sides = || now.sides.map(|s| s.map(id)) != before.sides.map(|s| s.map(id));
    id(by_path) != id(before.db)
        || id(now.db) != id(before.db)
        || match way {
            Way::Immutable => now != *before,
            // A running T3 writes its side files all the time; that they came or went explains only a failure.
            Way::Locked => has_failed && has_other_sides(),
        }
}

fn query<T>(
    dir: &Dir,
    name: &str,
    way: Way,
    read: impl FnOnce(&Transaction<'_>) -> Result<T, ReadError>,
) -> Result<T, ReadError> {
    let path = dir.real_path().join(name);
    let path = path.to_str().ok_or(UNREADABLE)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let layer = read_only::name().map_err(|_| UNREADABLE)?;
    let uri = uri(path, way, cfg!(windows));
    let mut conn =
        Connection::open_with_flags_and_vfs(uri, flags, layer).map_err(|_| UNREADABLE)?;
    #[cfg(test)]
    hooks::opened(&mut conn);
    conn.busy_timeout(BUSY_TIMEOUT).map_err(sql_error)?;
    // The layer gives no temporary file.
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(sql_error)?;
    read(&conn.transaction().map_err(sql_error)?)
}

pub(super) fn sql_error(error: rusqlite::Error) -> ReadError {
    if error.sqlite_extended_error_code() == Some(ffi::SQLITE_IOERR_LOCK) {
        return UNSAFE_DRIVE;
    }
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => CHANGED,
        // SQLite cannot use a side file.
        Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly) => START_T3,
        _ => UNREADABLE,
    }
}

/// An empty host and then the path, so a Windows share keeps both its slashes: `file:////server/share`.
fn uri(path: &str, way: Way, is_windows: bool) -> String {
    let path = if is_windows {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        let share = path.strip_prefix(r"UNC\").map(|share| format!("//{share}"));
        share
            .unwrap_or_else(|| format!("/{path}"))
            .replace('\\', "/")
    } else {
        path.to_owned()
    };
    let path = path.replace('%', "%25");
    let path = path.replace('?', "%3F").replace('#', "%23");
    let way = match way {
        Way::Locked => "readonly_shm=1",
        Way::Immutable => "immutable=1",
    };
    format!("file://{path}?{way}")
}

/// What a test does just before SQLite opens the files, and what SQLite then did on this thread.
#[cfg(test)]
pub(super) mod hooks {
    use std::cell::{Cell, RefCell};

    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use rusqlite::{Connection, StatementStatus};

    type Act = Box<dyn FnOnce()>;

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<Act>> = const { RefCell::new(None) };
        static OPENED: Cell<usize> = const { Cell::new(0) };
        static STATEMENTS: RefCell<Vec<(String, i32)>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn on_before_open(act: impl FnOnce() + 'static) {
        BEFORE_OPEN.set(Some(Box::new(act)));
    }

    pub(super) fn before_open() {
        if let Some(act) = BEFORE_OPEN.take() {
            act();
        }
    }

    pub(super) fn opened(conn: &mut Connection) {
        OPENED.set(OPENED.get() + 1);
        let record = |event: TraceEvent<'_>| {
            if let TraceEvent::Profile(statement, _) = event {
                let scanned = statement.get_status(StatementStatus::FullscanStep);
                let sql = statement.sql().into_owned();
                STATEMENTS.with_borrow_mut(|all| all.push((sql, scanned)));
            }
        };
        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(record))
            .expect("trace");
    }

    /// How often SQLite opened a database since the last call.
    pub(in crate::t3) fn take_opened() -> usize {
        OPENED.take()
    }

    /// Every statement SQLite finished since the last call, with the steps of its full scans.
    pub(in crate::t3) fn take_statements() -> Vec<(String, i32)> {
        STATEMENTS.take()
    }
}
