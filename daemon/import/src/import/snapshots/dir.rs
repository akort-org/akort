// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, symlink-refusing directory traversal and bounded file readers for snapshots.

use std::fs;
use std::io::{BufRead, Read};
use std::path::Path;

use super::is_denylisted_path;
use crate::error::{Rejection, invalid};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::import) enum Entry {
    Dir,
    File,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DirEntry {
    pub(super) name: String,
    pub(super) kind: Entry,
    pub(super) size: u64,
    pub(super) mtime_ns: i64,
}

pub(super) type Entries = Vec<DirEntry>;

pub(super) fn has(entries: &Entries, name: &str, kind: Entry) -> bool {
    entries.iter().any(|e| e.name == name && e.kind == kind)
}

fn guard(path: &Path) -> Result<(), Rejection> {
    if is_denylisted_path(path) {
        return Err(invalid());
    }
    #[cfg(any(test, feature = "test-support"))]
    super::super::source::hooks::record_opened_path(path);
    Ok(())
}

pub(in crate::import) enum Loaded {
    Bytes(Vec<u8>),
    TooLarge,
}

pub(in crate::import) fn load_bounded(
    file: fs::File,
    max_bytes: usize,
) -> Result<Loaded, Rejection> {
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    Ok(if bytes.len() > max_bytes {
        Loaded::TooLarge
    } else {
        Loaded::Bytes(bytes)
    })
}

/// Reads one `\n`-delimited line into `buf`, draining and flagging lines larger than `max_bytes`.
pub(super) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(saw_any.then_some(oversized));
        }
        saw_any = true;
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            if !oversized {
                if buf.len() + nl > max_bytes {
                    oversized = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(&available[..nl]);
                }
            }
            reader.consume(nl + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(oversized));
        }
        let len = available.len();
        if !oversized {
            if buf.len() + len > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }
}

#[cfg(unix)]
mod platform {
    use std::fs;
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    use super::super::is_denylisted_name;
    use super::{DirEntry, Entries, Entry, guard};
    use crate::error::{Rejection, invalid};

    pub(in crate::import) struct Dir {
        fd: OwnedFd,
        pub path: PathBuf,
    }

    fn kind(mode: rustix::fs::RawMode) -> Entry {
        match FileType::from_raw_mode(mode) {
            FileType::Directory => Entry::Dir,
            FileType::RegularFile => Entry::File,
            _ => Entry::Other,
        }
    }

    impl Dir {
        pub(in crate::import) fn open(path: &Path) -> Result<Self, Rejection> {
            guard(path)?;
            let fd = crate::docs::open_root(path).map_err(|_| invalid())?;
            Ok(Self {
                fd,
                path: path.to_path_buf(),
            })
        }

        /// Sorted entries charged against `budget`; denylisted names and symlinks are skipped cleanly.
        #[allow(clippy::unnecessary_cast)]
        pub(in crate::import::snapshots) fn entries(
            &self,
            budget: &mut usize,
        ) -> Result<Entries, Rejection> {
            let mut out = Vec::new();
            for entry in rustix::fs::Dir::read_from(&self.fd).map_err(|_| invalid())? {
                let entry = entry.map_err(|_| invalid())?;
                let name = entry.file_name();
                if name == c"." || name == c".." {
                    continue;
                }
                let Some(next) = budget.checked_sub(1) else {
                    break;
                };
                *budget = next;
                let Ok(name) = name.to_str() else {
                    continue;
                };
                if is_denylisted_name(name) {
                    continue;
                }
                let stat = match rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => stat,
                    Err(_) => continue,
                };
                if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink {
                    continue;
                }
                let mtime_ns = (stat.st_mtime as i64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(stat.st_mtime_nsec as i64);
                out.push(DirEntry {
                    name: name.to_owned(),
                    kind: kind(stat.st_mode),
                    size: stat.st_size.max(0) as u64,
                    mtime_ns,
                });
            }
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        }

        pub(in crate::import) fn child(&self, name: &str) -> Result<Self, Rejection> {
            let path = self.path.join(name);
            guard(&path)?;
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd =
                rustix::fs::openat(&self.fd, name, flags, Mode::empty()).map_err(|_| invalid())?;
            Ok(Self { fd, path })
        }

        pub(in crate::import) fn open_file(&self, name: &str) -> Result<fs::File, Rejection> {
            guard(&self.path.join(name))?;
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd =
                rustix::fs::openat(&self.fd, name, flags, Mode::empty()).map_err(|_| invalid())?;
            let stat = rustix::fs::fstat(&fd).map_err(|_| invalid())?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(invalid());
            }
            Ok(fs::File::from(fd))
        }

        pub(in crate::import) fn open_file_ro(
            &self,
            name: &str,
        ) -> Result<Option<fs::File>, Rejection> {
            guard(&self.path.join(name))?;
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = match rustix::fs::openat(&self.fd, name, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(_) => return Err(invalid()),
            };
            let stat = rustix::fs::fstat(&fd).map_err(|_| invalid())?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(invalid());
            }
            Ok(Some(fs::File::from(fd)))
        }

        pub(in crate::import::snapshots) fn open_relative_file(
            &self,
            rel: &str,
        ) -> Result<fs::File, Rejection> {
            let parts: Vec<&str> = rel.split('/').collect();
            if parts.is_empty()
                || parts
                    .iter()
                    .any(|p| p.is_empty() || *p == "." || *p == ".." || is_denylisted_name(p))
            {
                return Err(invalid());
            }
            if parts.len() == 1 {
                return self.open_file(parts[0]);
            }
            let mut cur = self.child(parts[0])?;
            for part in &parts[1..parts.len() - 1] {
                cur = cur.child(part)?;
            }
            cur.open_file(parts[parts.len() - 1])
        }

        pub(in crate::import) fn stat(&self, name: &str) -> Option<(Entry, u64)> {
            rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
                .ok()
                .map(|stat| (kind(stat.st_mode), stat.st_size.max(0) as u64))
        }
    }

    pub(in crate::import) fn same_file(file: &fs::File, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), fs::symlink_metadata(path)) {
            (Ok(opened), Ok(named)) => {
                !named.file_type().is_symlink()
                    && (opened.dev(), opened.ino()) == (named.dev(), named.ino())
            }
            _ => false,
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::super::{is_denylisted_name, is_link};
    use super::{DirEntry, Entries, Entry, guard};
    use crate::error::{Rejection, invalid};

    pub(in crate::import) struct Dir {
        pub path: PathBuf,
    }

    fn kind(meta: &fs::Metadata) -> Entry {
        if is_link(meta) {
            Entry::Other
        } else if meta.is_dir() {
            Entry::Dir
        } else if meta.is_file() {
            Entry::File
        } else {
            Entry::Other
        }
    }

    impl Dir {
        pub(in crate::import) fn open(path: &Path) -> Result<Self, Rejection> {
            guard(path)?;
            let meta = fs::symlink_metadata(path).map_err(|_| invalid())?;
            if kind(&meta) != Entry::Dir {
                return Err(invalid());
            }
            Ok(Self {
                path: path.to_path_buf(),
            })
        }

        pub(in crate::import::snapshots) fn entries(
            &self,
            budget: &mut usize,
        ) -> Result<Entries, Rejection> {
            let mut out = Vec::new();
            for entry in fs::read_dir(&self.path).map_err(|_| invalid())? {
                let entry = entry.map_err(|_| invalid())?;
                let Some(next) = budget.checked_sub(1) else {
                    break;
                };
                *budget = next;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if is_denylisted_name(&name) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                if is_link(&meta) {
                    continue;
                }
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|d| i64::try_from(d.as_nanos()).ok())
                    .unwrap_or(0);
                out.push(DirEntry {
                    name,
                    kind: kind(&meta),
                    size: meta.len(),
                    mtime_ns,
                });
            }
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        }

        pub(in crate::import) fn child(&self, name: &str) -> Result<Self, Rejection> {
            Self::open(&self.path.join(name))
        }

        pub(in crate::import) fn open_file(&self, name: &str) -> Result<fs::File, Rejection> {
            let path = self.path.join(name);
            guard(&path)?;
            let meta = fs::symlink_metadata(&path).map_err(|_| invalid())?;
            if kind(&meta) != Entry::File {
                return Err(invalid());
            }
            #[cfg(windows)]
            let file = crate::import::source::open_no_reparse(&path).map_err(|_| invalid())?;
            #[cfg(not(windows))]
            let file = fs::File::open(&path).map_err(|_| invalid())?;
            let opened = file.metadata().map_err(|_| invalid())?;
            if kind(&opened) != Entry::File {
                return Err(invalid());
            }
            Ok(file)
        }

        pub(in crate::import) fn open_file_ro(
            &self,
            name: &str,
        ) -> Result<Option<fs::File>, Rejection> {
            let path = self.path.join(name);
            guard(&path)?;
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(invalid()),
            };
            if kind(&meta) != Entry::File {
                return Err(invalid());
            }
            #[cfg(windows)]
            let file = match crate::import::source::open_no_reparse(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(invalid()),
            };
            #[cfg(not(windows))]
            let file = match fs::File::open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(invalid()),
            };
            let opened = file.metadata().map_err(|_| invalid())?;
            if kind(&opened) != Entry::File {
                return Err(invalid());
            }
            Ok(Some(file))
        }

        pub(in crate::import::snapshots) fn open_relative_file(
            &self,
            rel: &str,
        ) -> Result<fs::File, Rejection> {
            let parts: Vec<&str> = rel.split('/').collect();
            if parts.is_empty()
                || parts
                    .iter()
                    .any(|p| p.is_empty() || *p == "." || *p == ".." || is_denylisted_name(p))
            {
                return Err(invalid());
            }
            if parts.len() == 1 {
                return self.open_file(parts[0]);
            }
            let mut cur = self.child(parts[0])?;
            for part in &parts[1..parts.len() - 1] {
                cur = cur.child(part)?;
            }
            cur.open_file(parts[parts.len() - 1])
        }

        pub(in crate::import) fn stat(&self, name: &str) -> Option<(Entry, u64)> {
            fs::symlink_metadata(self.path.join(name))
                .ok()
                .map(|meta| (kind(&meta), meta.len()))
        }
    }

    pub(in crate::import) fn same_file(file: &fs::File, path: &Path) -> bool {
        if !fs::symlink_metadata(path).is_ok_and(|meta| kind(&meta) == Entry::File) {
            return false;
        }
        #[cfg(windows)]
        {
            use crate::import::source::{file_identity, open_no_reparse};
            let named = open_no_reparse(path).ok();
            let named = named.as_ref().and_then(file_identity);
            named.is_some() && named == file_identity(file)
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            true
        }
    }
}

pub(in crate::import) use platform::{Dir, same_file};

pub(in crate::import) fn split(path: &Path) -> Result<(&Path, &str), Rejection> {
    match (
        path.parent(),
        path.file_name().and_then(|name| name.to_str()),
    ) {
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(invalid()),
    }
}
