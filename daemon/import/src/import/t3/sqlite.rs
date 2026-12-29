// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only SQLite opener that never writes beside the source database.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::error::{Rejection, invalid, unsupported};
use crate::import::snapshots::{Dir, Entry, MAX_SNAPSHOT_DB_BYTES, T3_DB, same_file, split};

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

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

fn wal_too_large(db: &'static str, db_bytes: u64, wal_bytes: u64) -> OpenError {
    tracing::warn!(
        reason = "umcode_wal_too_large",
        db,
        db_bytes,
        wal_bytes,
        limit_bytes = MAX_SNAPSHOT_DB_BYTES
    );
    OpenError::WalTooLarge
}

fn len_of(file: &fs::File) -> Result<u64, Rejection> {
    Ok(file.metadata().map_err(|_| invalid())?.len())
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
        encoded.push_str("?mode=ro");
    }
    Ok(encoded)
}

/// Private `0o700` temp directory under `state_dir` for crashed WAL without `-shm` (<= 64 MiB).
struct PrivateWalCopy {
    dir: PathBuf,
    db_path: PathBuf,
}

impl PrivateWalCopy {
    fn new(
        dir: &Dir,
        db_name: &str,
        label: &'static str,
        db_file: &mut fs::File,
        state_dir: &Path,
    ) -> Result<Self, OpenError> {
        let wal_name = format!("{db_name}-wal");
        let mut wal_file = dir.open_file(&wal_name)?;
        let (db_len, wal_len) = (len_of(db_file)?, len_of(&wal_file)?);
        if db_len.saturating_add(wal_len) > MAX_SNAPSHOT_DB_BYTES {
            return Err(wal_too_large(label, db_len, wal_len));
        }
        let temp_dir = state_dir.join(format!(".import-wal-{}", uuid::Uuid::now_v7()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&temp_dir).map_err(|_| unsupported())?;
        let db_dest = temp_dir.join("copy.sqlite");
        let wal_dest = temp_dir.join("copy.sqlite-wal");
        let copy = Self {
            dir: temp_dir,
            db_path: db_dest.clone(),
        };
        #[cfg(test)]
        hooks::before_copy();
        let copied_db = copy_bounded_private(db_file, &db_dest, MAX_SNAPSHOT_DB_BYTES)?;
        if copied_db > MAX_SNAPSHOT_DB_BYTES {
            let db_len = len_of(db_file)?.max(copied_db);
            return Err(wal_too_large(label, db_len, len_of(&wal_file)?));
        }
        let remaining = MAX_SNAPSHOT_DB_BYTES - copied_db;
        let copied_wal = copy_bounded_private(&mut wal_file, &wal_dest, remaining)?;
        if copied_wal > remaining {
            let wal_len = len_of(&wal_file)?.max(copied_wal);
            return Err(wal_too_large(label, copied_db, wal_len));
        }
        if !same_file(db_file, &dir.path.join(db_name))
            || !same_file(&wal_file, &dir.path.join(&wal_name))
        {
            return Err(invalid().into());
        }
        Ok(copy)
    }
}

impl Drop for PrivateWalCopy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Copies at most one byte over `max_bytes`; a larger result than `max_bytes` means the file did not fit.
fn copy_bounded_private(src: &mut fs::File, dest: &Path, max_bytes: u64) -> Result<u64, Rejection> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(dest).map_err(|_| unsupported())?;
    src.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
    let copied =
        std::io::copy(&mut Read::take(src, max_bytes + 1), &mut out).map_err(|_| invalid())?;
    out.flush().map_err(|_| unsupported())?;
    Ok(copied)
}

pub(super) struct OpenedSqlite {
    pub(super) conn: Connection,
    _shm_guard: Option<fs::File>,
    _copy: Option<PrivateWalCopy>,
    file: fs::File,
    db_path: PathBuf,
    pub(super) dir: Dir,
}

impl OpenedSqlite {
    pub(super) fn verify_unchanged(&self) -> Result<(), Rejection> {
        if self._copy.is_none() && !same_file(&self.file, &self.db_path) {
            return Err(invalid());
        }
        Ok(())
    }
}

fn header_of(file: &mut fs::File) -> Result<[u8; 100], Rejection> {
    let mut header = [0u8; 100];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut header))
        .map_err(|_| invalid())?;
    Ok(header)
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

    enum OpenMode {
        DirectRo,
        DirectImmutable,
        CrashedWalCopy,
    }

    let mut shm_guard: Option<fs::File> = None;
    let mode = match (header[18], header[19]) {
        (1, 1) => OpenMode::DirectRo,
        (2, 2) => {
            if let Some((kind, _)) = wal_stat
                && kind != Entry::File
            {
                return Err(invalid().into());
            }
            if shm_stat.is_some_and(|(kind, _)| kind == Entry::File) {
                match dir.open_file_ro(&shm_name)? {
                    Some(shm_file) => {
                        if let Some((kind, _)) = dir.stat(&wal_name)
                            && kind != Entry::File
                        {
                            return Err(invalid().into());
                        }
                        shm_guard = Some(shm_file);
                        OpenMode::DirectRo
                    }
                    None => match dir.stat(&wal_name) {
                        None | Some((Entry::File, 0)) => OpenMode::DirectImmutable,
                        Some((Entry::File, _)) => OpenMode::CrashedWalCopy,
                        Some(_) => return Err(invalid().into()),
                    },
                }
            } else if shm_stat.is_some() {
                return Err(invalid().into());
            } else {
                match wal_stat {
                    None | Some((Entry::File, 0)) => OpenMode::DirectImmutable,
                    Some((Entry::File, _)) => OpenMode::CrashedWalCopy,
                    Some(_) => return Err(invalid().into()),
                }
            }
        }
        _ => return Err(invalid().into()),
    };

    let copy = match mode {
        OpenMode::CrashedWalCopy => Some(PrivateWalCopy::new(
            &dir, db_name, label, &mut file, state_dir,
        )?),
        OpenMode::DirectRo | OpenMode::DirectImmutable => None,
    };

    #[cfg(any(test, feature = "test-support"))]
    super::super::source::hooks::before_open();

    let open_immutable = |db_path: &Path| -> Result<Connection, Rejection> {
        let uri = sqlite_uri(db_path, true)?;
        let conn = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql_failed)?;
        conn.pragma_update(None, "query_only", true)
            .map_err(sql_failed)?;
        Ok(conn)
    };

    let conn = match mode {
        OpenMode::DirectRo => {
            #[cfg(any(test, feature = "test-support"))]
            super::super::source::hooks::record_opened_path(&db_path);
            let uri = sqlite_uri(&db_path, false)?;
            let conn = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(sql_failed)?;
            if !same_file(&file, &db_path) {
                return Err(invalid().into());
            }
            conn.busy_timeout(Duration::from_millis(5000))
                .map_err(sql_failed)?;
            conn.pragma_update(None, "query_only", true)
                .map_err(sql_failed)?;
            if shm_guard.is_some() {
                match conn.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0)) {
                    Ok(_) => conn,
                    Err(err) => {
                        drop(conn);
                        shm_guard = None;
                        if dir.stat(&shm_name).is_none()
                            && matches!(dir.stat(&wal_name), None | Some((Entry::File, 0)))
                        {
                            open_immutable(&db_path)?
                        } else {
                            return Err(sql_failed(err).into());
                        }
                    }
                }
            } else {
                conn
            }
        }
        OpenMode::DirectImmutable => {
            #[cfg(any(test, feature = "test-support"))]
            super::super::source::hooks::record_opened_path(&db_path);
            open_immutable(&db_path)?
        }
        OpenMode::CrashedWalCopy => {
            let target = &copy.as_ref().ok_or_else(invalid)?.db_path;
            let conn = Connection::open_with_flags(
                target,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(sql_failed)?;
            // Trigger WAL recovery inside our private temp dir before locking down query_only.
            let _: i64 = conn
                .query_row("PRAGMA schema_version", [], |row| row.get(0))
                .map_err(sql_failed)?;
            conn.pragma_update(None, "query_only", true)
                .map_err(sql_failed)?;
            conn
        }
    };

    let opened = OpenedSqlite {
        conn,
        _shm_guard: shm_guard,
        _copy: copy,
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
