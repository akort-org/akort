// SPDX-License-Identifier: AGPL-3.0-only

//! A layer over SQLite's own file access that can neither create, write nor delete a file. SQLite opens `-shm` past it, so a database also needs `readonly_shm=1`.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int};
use std::ptr::null_mut;
use std::sync::OnceLock;

use rusqlite::ffi::{self, sqlite3_file, sqlite3_vfs};

const NAME: &CStr = c"akort-read-only";
/// On Apple systems the default one, `unix`, makes a lock folder beside the database if the drive has no locks; on the Mac's own disk both take the same locks.
const SYSTEM: &CStr = if cfg!(windows) {
    c"win32"
} else if cfg!(target_vendor = "apple") {
    c"unix-posix"
} else {
    c"unix"
};

/// The name to open a database with. It is never SQLite's default, so no other database goes through it.
pub(super) fn name() -> Result<&'static CStr, c_int> {
    static REGISTERED: OnceLock<c_int> = OnceLock::new();
    match *REGISTERED.get_or_init(register) {
        ffi::SQLITE_OK => Ok(NAME),
        code => {
            tracing::error!(below = ?SYSTEM, code, "SQLite's file access for reading T3 is missing");
            Err(code)
        }
    }
}

fn register() -> c_int {
    // SAFETY: the name ends with a zero, and SQLite starts itself if it has not yet.
    let system = unsafe { ffi::sqlite3_vfs_find(SYSTEM.as_ptr()) };
    if system.is_null() {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: SQLite's own tables are never freed, and nobody writes these two fields.
    let (file_size, max_path) = unsafe { ((*system).szOsFile, (*system).mxPathname) };
    let layer = Box::leak(Box::new(sqlite3_vfs {
        iVersion: 2,
        szOsFile: file_size,
        mxPathname: max_path,
        pNext: null_mut(),
        zName: NAME.as_ptr(),
        pAppData: system.cast(),
        xOpen: Some(open),
        xDelete: Some(delete),
        xAccess: Some(access),
        xFullPathname: Some(full_path),
        xDlOpen: None,
        xDlError: None,
        xDlSym: None,
        xDlClose: None,
        xRandomness: Some(randomness),
        xSleep: Some(sleep),
        xCurrentTime: Some(time),
        xGetLastError: Some(last_error),
        xCurrentTimeInt64: Some(time_int64),
        xSetSystemCall: None,
        xGetSystemCall: None,
        xNextSystemCall: None,
    }));
    // SAFETY: the table and its name live until the process ends; zero keeps the default as it is.
    unsafe { ffi::sqlite3_vfs_register(layer, 0) }
}

unsafe extern "C" fn open(
    layer: *mut sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut sqlite3_file,
    flags: c_int,
    flags_out: *mut c_int,
) -> c_int {
    const KNOWN: c_int =
        ffi::SQLITE_OPEN_MAIN_DB | ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_JOURNAL;
    const CHANGES: c_int = ffi::SQLITE_OPEN_READWRITE
        | ffi::SQLITE_OPEN_CREATE
        | ffi::SQLITE_OPEN_EXCLUSIVE
        | ffi::SQLITE_OPEN_DELETEONCLOSE;
    // A temporary file, which has no name, or another one that reading never needs.
    if name.is_null() || flags & KNOWN == 0 {
        // SAFETY: SQLite gives room for a file; without methods it will not close it.
        unsafe { (*file).pMethods = std::ptr::null() };
        return ffi::SQLITE_CANTOPEN;
    }
    let flags = flags & !CHANGES | ffi::SQLITE_OPEN_READONLY;
    // SAFETY: as in `hand_on`; `file` has room for the system's file, because the layer asks for the same size.
    unsafe {
        let system: *mut sqlite3_vfs = (*layer).pAppData.cast();
        let call = (*system).xOpen;
        call.map_or(ffi::SQLITE_ERROR, |call| {
            call(system, name, file, flags, flags_out)
        })
    }
}

unsafe extern "C" fn delete(_: *mut sqlite3_vfs, _: *const c_char, _: c_int) -> c_int {
    ffi::SQLITE_IOERR_DELETE
}

macro_rules! hand_on {
    ($($name:ident: $method:ident($($arg:ident: $type:ty),*);)*) => {$(
        unsafe extern "C" fn $name(layer: *mut sqlite3_vfs, $($arg: $type),*) -> c_int {
            // SAFETY: SQLite passes the table of `register`, whose `pAppData` is the system's own, and the arguments go on as they came.
            unsafe {
                let system: *mut sqlite3_vfs = (*layer).pAppData.cast();
                (*system).$method.map_or(ffi::SQLITE_ERROR, |call| call(system, $($arg),*))
            }
        }
    )*};
}

hand_on! {
    access: xAccess(name: *const c_char, flags: c_int, result: *mut c_int);
    full_path: xFullPathname(name: *const c_char, len: c_int, path: *mut c_char);
    randomness: xRandomness(len: c_int, bytes: *mut c_char);
    sleep: xSleep(micros: c_int);
    time: xCurrentTime(days: *mut f64);
    last_error: xGetLastError(len: c_int, text: *mut c_char);
    time_int64: xCurrentTimeInt64(millis: *mut ffi::sqlite3_int64);
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, OpenFlags};

    use super::*;
    use crate::tests::TempDir;

    fn through_the_layer(path: &std::path::Path) -> rusqlite::Result<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
        Connection::open_with_flags_and_vfs(path, flags, name().expect("registered"))
    }

    #[test]
    fn nothing_is_created_written_or_deleted_even_if_sqlite_asks_for_it() {
        let tmp = TempDir::new("layer");
        let db = tmp.path().join("db");
        assert!(through_the_layer(&db).is_err());
        assert!(!db.exists());

        let sql = "CREATE TABLE t (body TEXT); INSERT INTO t VALUES ('kept');";
        Connection::open(&db)
            .and_then(|db| db.execute_batch(sql))
            .expect("seed");
        let before = std::fs::read(&db).expect("read");
        let conn = through_the_layer(&db).expect("open");
        for sql in [
            "INSERT INTO t VALUES ('new')",
            "DROP TABLE t",
            "VACUUM",
            "PRAGMA journal_mode = WAL",
        ] {
            let result = conn.execute_batch(sql);
            let has_changed = std::fs::read(&db).expect("read") != before;
            assert!(!has_changed, "{sql}: {result:?}");
        }
        drop(conn);
        assert_eq!(std::fs::read_dir(tmp.path()).expect("list").count(), 1);

        let path = std::ffi::CString::new(db.to_str().expect("text")).expect("path");
        // SAFETY: both names end with a zero and live through the call.
        let code = unsafe {
            let layer = ffi::sqlite3_vfs_find(NAME.as_ptr());
            (*layer)
                .xDelete
                .map(|delete| delete(layer, path.as_ptr(), 0))
        };
        assert_eq!(code, Some(ffi::SQLITE_IOERR_DELETE));
        assert!(db.exists());
    }

    #[test]
    fn a_query_that_needs_a_temporary_file_fails() {
        let tmp = TempDir::new("layer-temp");
        let db = tmp.path().join("db");
        Connection::open(&db)
            .and_then(|db| db.execute_batch("CREATE TABLE t (i)"))
            .expect("seed");
        let conn = through_the_layer(&db).expect("open");
        // More than SQLite sorts without a file.
        let sort = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
            SELECT max(length(s)) FROM (SELECT hex(i) || 'some more bytes' s FROM n ORDER BY s LIMIT -1 OFFSET 1)";
        let sorted = |store: &str| {
            conn.execute_batch(&format!("PRAGMA temp_store = {store}"))
                .expect("store");
            conn.query_row(sort, [], |row| row.get::<_, i64>(0))
        };
        let error = sorted("FILE").expect_err("no file");
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::CannotOpen)
        );
        assert!(sorted("MEMORY").is_ok());
    }

    #[test]
    fn a_database_of_akort_never_goes_through_the_layer() {
        name().expect("registered");
        // SAFETY: a null name asks for the default one, whose name ends with a zero.
        let default = unsafe { CStr::from_ptr((*ffi::sqlite3_vfs_find(std::ptr::null())).zName) };
        assert_ne!(default, NAME);

        let tmp = TempDir::new("layer-own");
        let db = tmp.path().join("own");
        let wal = tmp.path().join("own-wal");
        let conn = Connection::open(&db).expect("open");
        conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t (i);")
            .expect("write");
        assert!(wal.exists());
        drop(conn);
        assert!(
            db.exists() && !wal.exists(),
            "SQLite may still create and delete"
        );
    }
}
