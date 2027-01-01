// SPDX-License-Identifier: AGPL-3.0-only
//! Which database files a source consists of, so that a replaced file is never taken for the scanned one.

use std::path::Path;

use super::fork_db::{FORK_DB, FORK_DIR, ForkDb};
use super::sqlite::OpenedSqlite;
use crate::import::snapshots::T3_DB;

/// Device and inode, or their equivalent.
pub(super) type FileId = (u64, u64);

/// None for a file that is absent, or is no plain file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::import) struct Databases {
    main: Option<FileId>,
    fork: Option<FileId>,
}

impl Databases {
    /// The files that the paths name now; none is opened on Unix, where a close would drop SQLite's locks.
    pub(in crate::import) fn named(root: &Path, is_dir: bool) -> Self {
        if !is_dir {
            return Self {
                main: file_at(root),
                fork: None,
            };
        }
        Self {
            main: file_at(&root.join(T3_DB)),
            fork: file_at(&root.join(FORK_DIR).join(FORK_DB)),
        }
    }

    /// The opened files; a fork database that cannot be opened counts as the file its path names.
    pub(super) fn opened(root: &Path, is_dir: bool, main: &OpenedSqlite, fork: &ForkDb) -> Self {
        Self {
            main: main.file_id(),
            fork: match fork {
                ForkDb::Ready(fork) => fork.sqlite.file_id(),
                ForkDb::Absent => None,
                ForkDb::Unreadable => Self::named(root, is_dir).fork,
            },
        }
    }
}

#[cfg(unix)]
fn file_at(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| (meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_at(path: &Path) -> Option<FileId> {
    let file = crate::import::source::open_no_reparse(path).ok()?;
    crate::import::source::file_identity(&file)
}

#[cfg(all(not(unix), not(windows)))]
fn file_at(path: &Path) -> Option<FileId> {
    path.is_file().then_some((0, 0))
}
