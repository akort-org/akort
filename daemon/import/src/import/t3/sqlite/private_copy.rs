// SPDX-License-Identifier: AGPL-3.0-only
//! The private copy of a database whose WAL cannot be read in place.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::OpenError;
use crate::error::{Rejection, invalid, unsupported};
use crate::import::snapshots::{Dir, MAX_SNAPSHOT_DB_BYTES, same_file};

const WAL_HEADER_BYTES: u64 = 32;

/// Changes with every write to a database file, checkpoints included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp(u64, SystemTime);

impl Stamp {
    pub(super) fn of(file: &fs::File) -> Result<Self, Rejection> {
        let meta = file.metadata().map_err(|_| invalid())?;
        Ok(Self(meta.len(), meta.modified().map_err(|_| invalid())?))
    }
}

/// Holds the salts, which change each time a writer starts the WAL over.
fn wal_header(wal: &mut fs::File) -> Result<Vec<u8>, Rejection> {
    let mut header = Vec::new();
    wal.seek(SeekFrom::Start(0))
        .and_then(|_| Read::take(wal, WAL_HEADER_BYTES).read_to_end(&mut header))
        .map_err(|_| invalid())?;
    Ok(header)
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

/// Private `0o700` temp directory under `state_dir` for a WAL that cannot be read in place (<= 64 MiB).
pub(super) struct PrivateWalCopy {
    dir: PathBuf,
    pub(super) db_path: PathBuf,
}

impl PrivateWalCopy {
    pub(super) fn new(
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
        let before = (Stamp::of(db_file)?, wal_header(&mut wal_file)?);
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
        super::hooks::before_copy();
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
        // A checkpoint or a restarted WAL would pair pages of one state with frames of another.
        if before != (Stamp::of(db_file)?, wal_header(&mut wal_file)?) {
            tracing::warn!(reason = "umcode_copy_raced", db = label);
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
