// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only SQLite opener that never writes beside the source database.

mod private_copy;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{Connection, OpenFlags, StatementStatus, ffi};

use self::private_copy::{PrivateWalCopy, Stamp};
use super::databases::FileId;
use super::reader::meter;
use crate::error::{Rejection, invalid, unsupported};
use crate::import::snapshots::{Dir, Entry, T3_DB, same_file, split};

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// SQLite's default of 2 MB drops inner pages between the rows of one thread and reads them again.
const PAGE_CACHE_KIB: i64 = 32 * 1024;
/// A twin reads each page once, so a large cache would only take memory.
const TWIN_CACHE_KIB: i64 = 2 * 1024;
const TWIN_BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const SHM_RETRIES: u32 = 10;
const SHM_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Why a database could not be opened; the size limit stays apart because the user can fix it.
pub(super) enum OpenError {
    WalTooLarge,
    Other(Rejection),
}

impl From<Rejection> for OpenError {
    fn from(rejection: Rejection) -> Self {
        Self::Other(rejection)
    }
}

impl From<OpenError> for Rejection {
    fn from(err: OpenError) -> Self {
        match err {
            OpenError::WalTooLarge => unsupported().with_reason(
                "Umcode closed without saving its database. Start Umcode once, quit it, then import again.",
            ),
            OpenError::Other(rejection) => rejection,
        }
    }
}

pub(super) fn sql_failed<E>(_: E) -> Rejection {
    invalid()
}

pub(super) fn sqlite_uri(path: &Path, immutable: bool) -> Result<String, Rejection> {
    let raw = path.to_str().ok_or_else(invalid)?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    #[cfg(windows)]
    let raw_owned = raw.replace('\\', "/");
    #[cfg(windows)]
    let raw = {
        if !raw_owned.starts_with('/') {
            encoded.push('/');
        }
        raw_owned.as_str()
    };
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            c => encoded.push(c),
        }
    }
    if immutable {
        encoded.push_str("?mode=ro&immutable=1");
    } else {
        encoded.push_str("?mode=ro&readonly_shm=1");
    }
    Ok(encoded)
}

pub(super) struct OpenedSqlite {
    pub(super) conn: Connection,
    _copy: Option<PrivateWalCopy>,
    /// Set for an immutable open, which takes no lock against a writer that starts later.
    unlocked: Option<Stamp>,
    file: fs::File,
    db_path: PathBuf,
    pub(super) dir: Dir,
}

impl OpenedSqlite {
    pub(super) fn verify_unchanged(&self) -> Result<(), Rejection> {
        if self._copy.is_none() && !same_file(&self.file, &self.db_path) {
            return Err(invalid());
        }
        if let Some(stamp) = self.unlocked
            && Stamp::of(&self.file)? != stamp
        {
            return Err(invalid());
        }
        Ok(())
    }

    /// The source file itself, also when a private copy is read.
    pub(super) fn file_id(&self) -> Option<FileId> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = self.file.metadata().ok()?;
            Some((meta.dev(), meta.ino()))
        }
        #[cfg(windows)]
        {
            super::super::source::file_identity(&self.file)
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            Some((0, 0))
        }
    }

    /// What other threads need to open the same file; None for a private copy.
    pub(super) fn twin(&self) -> Option<Twin<'_>> {
        self._copy.is_none().then_some(Twin {
            file: &self.file,
            db_path: &self.db_path,
            immutable: self.unlocked.is_some(),
        })
    }
}

/// Opens the file of an `OpenedSqlite` again; its read transaction must stay open, as that keeps the WAL in place.
pub(super) struct Twin<'a> {
    file: &'a fs::File,
    db_path: &'a Path,
    immutable: bool,
}

impl Twin<'_> {
    pub(super) fn connect(&self) -> Result<Connection, Rejection> {
        let mut conn = connect(&sqlite_uri(self.db_path, self.immutable)?)?;
        if !same_file(self.file, self.db_path) {
            return Err(invalid());
        }
        conn.busy_timeout(TWIN_BUSY_TIMEOUT).map_err(sql_failed)?;
        load_schema_from_shm(&mut conn).map_err(sql_failed)?;
        conn.pragma_update(None, "cache_size", -TWIN_CACHE_KIB)
            .map_err(sql_failed)?;
        Ok(conn)
    }
}

fn header_of(file: &mut fs::File) -> Result<[u8; 100], Rejection> {
    let mut header = [0u8; 100];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut header))
        .map_err(|_| invalid())?;
    Ok(header)
}

fn connect(uri: &str) -> Result<Connection, Rejection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(uri, flags).map_err(sql_failed)
}

fn open_immutable(db_path: &Path) -> Result<Connection, Rejection> {
    let mut conn = connect(&sqlite_uri(db_path, true)?)?;
    load_schema(&mut conn).map_err(sql_failed)?;
    Ok(conn)
}

/// Loading the schema recovers the WAL inside the private directory.
fn open_copy(copy: &PrivateWalCopy) -> Result<Connection, Rejection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = Connection::open_with_flags(&copy.db_path, flags).map_err(sql_failed)?;
    load_schema(&mut conn).map_err(sql_failed)?;
    Ok(conn)
}

/// The SHM of a live writer that lacks a read mark or a valid header, which a reader may not repair.
fn shm_is_unusable(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_extended_error_code(),
        Some(ffi::SQLITE_READONLY_CANTINIT | ffi::SQLITE_READONLY_RECOVERY)
    )
}

/// A writer that has just started repairs its SHM at once, so a short wait avoids a needless copy.
fn load_schema_from_shm(conn: &mut Connection) -> rusqlite::Result<()> {
    for _ in 0..SHM_RETRIES {
        match load_schema(conn) {
            Err(err) if shm_is_unusable(&err) => std::thread::sleep(SHM_RETRY_DELAY),
            loaded => return loaded,
        }
    }
    load_schema(conn)
}

/// Loads the schema without its `ANALYZE` statistics, which could favor a scan, and forbids writes.
fn load_schema(conn: &mut Connection) -> rusqlite::Result<()> {
    let in_statistics = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&in_statistics);
    let mut last_steps = 0;
    // SQLite reads the schema table first; a step count that falls back marks its next statement.
    let watch = move |event: TraceEvent<'_>| {
        if let TraceEvent::Row(stmt) = event {
            let steps = stmt.get_status(StatementStatus::VmStep);
            if steps < last_steps {
                in_statistics.store(true, Ordering::Relaxed);
            }
            last_steps = steps;
        }
    };
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_ROW, Some(watch))?;
    // SQLite keeps its default estimates when the read of its statistics is interrupted.
    conn.progress_handler(1, Some(move || stop.load(Ordering::Relaxed)))?;
    let loaded = conn.prepare("SELECT 1 FROM sqlite_master").map(drop);
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)?;
    meter(conn)?;
    loaded?;
    conn.pragma_update(None, "cache_size", -PAGE_CACHE_KIB)?;
    conn.pragma_update(None, "query_only", true)
}

/// Live-safe read-only SQLite opener: never writes or creates sidecars in the source directory.
pub(super) fn open_sqlite_readonly(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
) -> Result<OpenedSqlite, Rejection> {
    let (dir, db_name) = if is_dir {
        (Dir::open(root)?, T3_DB)
    } else {
        let (parent, name) = split(root)?;
        (Dir::open(parent)?, name)
    };
    Ok(open_sqlite_in(dir, db_name, "main", state_dir)?)
}

/// Opens `db_name` below an already checked directory; `label` names the database in diagnostics.
pub(super) fn open_sqlite_in(
    dir: Dir,
    db_name: &str,
    label: &'static str,
    state_dir: &Path,
) -> Result<OpenedSqlite, OpenError> {
    let db_path = dir.path.join(db_name);
    let mut file = dir.open_file(db_name)?;
    let header = header_of(&mut file)?;
    if &header[..16] != SQLITE_MAGIC {
        return Err(invalid().into());
    }
    if !same_file(&file, &db_path) {
        return Err(invalid().into());
    }

    let shm_name = format!("{db_name}-shm");
    let wal_name = format!("{db_name}-wal");
    let journal_name = format!("{db_name}-journal");
    let shm_stat = dir.stat(&shm_name);
    let wal_stat = dir.stat(&wal_name);
    let journal_stat = dir.stat(&journal_name);
    if let Some((kind, _)) = journal_stat
        && kind != Entry::File
    {
        return Err(invalid().into());
    }

    #[derive(Clone, Copy, PartialEq)]
    enum OpenMode {
        DirectRo,
        DirectImmutable,
        WalCopy,
    }

    let mode = match (header[18], header[19]) {
        (1, 1) => OpenMode::DirectRo,
        (2, 2) => match (shm_stat, wal_stat) {
            (Some((kind, _)), _) | (_, Some((kind, _))) if kind != Entry::File => {
                return Err(invalid().into());
            }
            // SQLite would create the missing WAL, and a running writer always has one.
            (_, None) | (None, Some((_, 0))) => OpenMode::DirectImmutable,
            (Some(_), Some(_)) => OpenMode::DirectRo,
            (None, Some(_)) => OpenMode::WalCopy,
        },
        _ => return Err(invalid().into()),
    };
    let copy_wal = |file: &mut fs::File| PrivateWalCopy::new(&dir, db_name, label, file, state_dir);
    let mut copy = match mode {
        OpenMode::WalCopy => Some(copy_wal(&mut file)?),
        OpenMode::DirectRo | OpenMode::DirectImmutable => None,
    };

    #[cfg(any(test, feature = "test-support"))]
    super::super::source::hooks::before_open();
    #[cfg(any(test, feature = "test-support"))]
    if copy.is_none() {
        super::super::source::hooks::record_opened_path(&db_path);
    }

    let mut unlocked = None;
    let conn = match mode {
        OpenMode::DirectRo => {
            let mut conn = connect(&sqlite_uri(&db_path, false)?)?;
            if !same_file(&file, &db_path) {
                return Err(invalid().into());
            }
            conn.busy_timeout(Duration::from_millis(5000))
                .map_err(sql_failed)?;
            match load_schema_from_shm(&mut conn) {
                Ok(()) => conn,
                Err(err) if shm_is_unusable(&err) => {
                    drop(conn);
                    tracing::warn!(reason = "umcode_shm_unusable", db = label, code = ?err.sqlite_extended_error_code());
                    open_copy(copy.insert(copy_wal(&mut file)?))?
                }
                Err(_)
                    if header[18] == 2
                        && dir.stat(&shm_name).is_none()
                        && matches!(dir.stat(&wal_name), None | Some((Entry::File, 0))) =>
                {
                    drop(conn);
                    unlocked = Some(Stamp::of(&file)?);
                    open_immutable(&db_path)?
                }
                Err(err) => return Err(sql_failed(err).into()),
            }
        }
        OpenMode::DirectImmutable => {
            unlocked = Some(Stamp::of(&file)?);
            open_immutable(&db_path)?
        }
        OpenMode::WalCopy => open_copy(copy.as_ref().ok_or_else(invalid)?)?,
    };

    let opened = OpenedSqlite {
        conn,
        _copy: copy,
        unlocked,
        file,
        db_path,
        dir,
    };
    opened.verify_unchanged()?;
    Ok(opened)
}

#[cfg(test)]
pub(super) mod hooks {
    use std::cell::RefCell;

    thread_local! {
        static BEFORE_COPY: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    /// Runs `act` on this thread after the size check of a crashed WAL and before its copy.
    pub(in crate::import::t3) fn on_before_copy(act: impl FnOnce() + 'static) {
        BEFORE_COPY.with(|hook| *hook.borrow_mut() = Some(Box::new(act)));
    }

    pub(super) fn before_copy() {
        if let Some(act) = BEFORE_COPY.with(|hook| hook.borrow_mut().take()) {
            act();
        }
    }
}
