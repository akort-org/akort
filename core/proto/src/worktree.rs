// SPDX-License-Identifier: AGPL-3.0-only

//! Linked git worktree detection and ephemeral worktree workspace path resolution.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::{fd::OwnedFd, unix::fs::MetadataExt};
#[cfg(windows)]
use std::os::windows::{ffi::OsStrExt, fs::{MetadataExt as _, OpenOptionsExt as _}, io::AsRawHandle as _};
use std::path::{Component, Path, PathBuf};
#[cfg(windows)]
use windows_sys::Win32::{Foundation::GENERIC_READ, Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, GetFileInformationByHandle,
}};
use crate::onboarding::normalize_workspace_key;

const MAX_GIT_META_BYTES: usize = 8 * 1024;
const MAX_GIT_CONFIG_BYTES: usize = 256 * 1024;
const MAX_ANCESTOR_LEVELS: usize = 16;
const STANDARD_REPO_DIRS: [&str; 4] = ["projects", "code", "dev", "src"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeIoError { UnsafeSymlink, NotRegularFile, InvalidMetadata, Io }
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitCheckoutKind {
    None,
    /// Independent standalone repository (`.git` dir, `--separate-git-dir` main checkout, or submodule).
    Standalone,
    /// Verified linked git worktree with optional non-bare main repository working tree root.
    LinkedWorktree { main_repo_root: Option<String> },
    /// Direct `.git` file pointing to a missing `<...>/.git/worktrees/<name>` admin directory.
    DanglingLinkedWorktree,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedWorkspace {
    Canonical(String),
    /// Verified linked worktree with no provable parent checkout or dangling linked worktree.
    LinkedWithoutParent,
    /// Deleted ephemeral worktree path that could not be uniquely resolved to a credible parent repo.
    UnresolvedEphemeral,
    /// Filesystem inspection failed due to an unsafe symlink, non-regular file, or I/O/metadata error.
    InspectionError(WorktreeIoError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EphemeralKind { Claude, DotWorktrees, T3, Codex }
#[derive(Debug, Clone, PartialEq, Eq)]
enum DirIdentity { #[cfg(unix)] Unix(u64, u64), Path(String) }
enum RepoMatch { Unique(String), None, Ambiguous }
enum OpenErr { NotFound, Io(WorktreeIoError) }
enum DotGitKind { Missing, Directory, RegularFile }
enum StartDir { Dir(DirHandle), Missing, NotDir }

#[cfg(windows)]
fn is_windows_reparse(meta: &fs::Metadata) -> bool {
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || meta.file_type().is_symlink()
}
#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_file_id(file: &File) -> Result<(u32, u32, u32), WorktreeIoError> {
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is POD and `file` is an open handle.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 { return Err(WorktreeIoError::Io); }
    let idx = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if info.dwVolumeSerialNumber == 0 || idx == 0 || idx == u64::MAX { return Err(WorktreeIoError::Io); }
    Ok((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)] { is_windows_reparse(meta) }
    #[cfg(not(windows))] { meta.file_type().is_symlink() }
}
impl RepoMatch {
    fn into_workspace(self) -> ResolvedWorkspace {
        match self { Self::Unique(p) => ResolvedWorkspace::Canonical(p), _ => ResolvedWorkspace::UnresolvedEphemeral }
    }
}
fn opt_open<T>(res: Result<T, OpenErr>) -> Result<Option<T>, WorktreeIoError> {
    match res { Ok(v) => Ok(Some(v)), Err(OpenErr::NotFound) => Ok(None), Err(OpenErr::Io(e)) => Err(e) }
}
fn lstat_opt(path: &Path) -> Result<Option<fs::Metadata>, WorktreeIoError> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(_) => Err(WorktreeIoError::Io),
    }
}

struct DirHandle { #[cfg(unix)] fd: OwnedFd, #[cfg(windows)] pinned_dirs: Vec<File>, real_path: PathBuf }

#[cfg(unix)]
impl DirHandle {
    const DIR_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY.union(rustix::fs::OFlags::DIRECTORY)
        .union(rustix::fs::OFlags::NOFOLLOW).union(rustix::fs::OFlags::NONBLOCK).union(rustix::fs::OFlags::CLOEXEC);

    fn open_target_root(_target: &Path) -> Result<Self, OpenErr> {
        let fd = rustix::fs::openat(rustix::fs::CWD, "/", Self::DIR_FLAGS, rustix::fs::Mode::empty())
            .map_err(|_| OpenErr::Io(WorktreeIoError::Io))?;
        Ok(Self { fd, real_path: PathBuf::from("/") })
    }
    fn clone_handle(&self) -> Result<Self, OpenErr> {
        Ok(Self { fd: self.fd.try_clone().map_err(|_| OpenErr::Io(WorktreeIoError::Io))?, real_path: self.real_path.clone() })
    }
    fn open_child_dir(&self, name: &OsStr) -> Result<Self, OpenErr> {
        use rustix::{fs::{AtFlags, FileType, Mode, openat, statat}, io::Errno};
        match openat(&self.fd, name, Self::DIR_FLAGS, Mode::empty()) {
            Ok(fd) => Ok(Self { fd, real_path: self.real_path.join(name) }),
            Err(Errno::NOENT) => Err(OpenErr::NotFound),
            Err(Errno::LOOP) => Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink)),
            Err(Errno::NOTDIR) => match statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink)),
                _ => Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
            },
            Err(_) => Err(OpenErr::Io(WorktreeIoError::Io)),
        }
    }
    fn stat_dot_git(&self) -> Result<DotGitKind, WorktreeIoError> {
        use rustix::{fs::{AtFlags, FileType, statat}, io::Errno};
        let st = match statat(&self.fd, ".git", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(DotGitKind::Missing),
            Err(_) => return Err(WorktreeIoError::Io),
        };
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => { self.open_dot_git_dir()?; Ok(DotGitKind::Directory) }
            FileType::RegularFile => Ok(DotGitKind::RegularFile),
            FileType::Symlink => Err(WorktreeIoError::UnsafeSymlink),
            _ => Err(WorktreeIoError::NotRegularFile),
        }
    }
    fn read_regular_file(&self, name: &str, max_bytes: usize) -> Result<Option<String>, WorktreeIoError> {
        use rustix::{fs::{FileType, Mode, OFlags, fstat, openat}, io::Errno};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match openat(&self.fd, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(WorktreeIoError::UnsafeSymlink),
            Err(Errno::NXIO) => return Err(WorktreeIoError::NotRegularFile),
            Err(_) => return Err(WorktreeIoError::Io),
        };
        let st = fstat(&fd).map_err(|_| WorktreeIoError::Io)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile { return Err(WorktreeIoError::NotRegularFile); }
        let size = u64::try_from(st.st_size).map_err(|_| WorktreeIoError::InvalidMetadata)?;
        if size > max_bytes as u64 { return Err(WorktreeIoError::InvalidMetadata); }
        read_bounded_utf8(File::from(fd), size as usize, max_bytes).map(Some)
    }
    fn same_dir(&self, other: &Self) -> Result<bool, WorktreeIoError> {
        let sa = rustix::fs::fstat(&self.fd).map_err(|_| WorktreeIoError::Io)?;
        let sb = rustix::fs::fstat(&other.fd).map_err(|_| WorktreeIoError::Io)?;
        Ok(sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino)
    }
}

#[cfg(windows)]
impl DirHandle {
    fn open_pinned(path: &Path, access: u32) -> Result<File, OpenErr> {
        // Withhold FILE_SHARE_DELETE so held ancestor handles block rename/delete swaps into reparse points.
        fs::OpenOptions::new().access_mode(access).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(path)
            .map_err(|e| if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) { OpenErr::NotFound } else { OpenErr::Io(WorktreeIoError::Io) })
    }
    fn open_pinned_dir(path: &Path) -> Result<File, OpenErr> {
        let h = Self::open_pinned(path, FILE_TRAVERSE | FILE_READ_ATTRIBUTES)?;
        let meta = h.metadata().map_err(|_| OpenErr::Io(WorktreeIoError::Io))?;
        if is_windows_reparse(&meta) { Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink)) }
        else if !meta.is_dir() { Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)) } else { Ok(h) }
    }
    fn clone_pinned(handles: &[File]) -> Result<Vec<File>, OpenErr> { handles.iter().map(|f| f.try_clone().map_err(|_| OpenErr::Io(WorktreeIoError::Io))).collect() }
    fn open_target_root(target: &Path) -> Result<Self, OpenErr> {
        use std::path::Prefix;
        let (mut comps, mut root) = (target.components(), PathBuf::new());
        let share_root = match comps.next() {
            Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => { root.push(p.as_os_str()); false }
            Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) => { root.push(p.as_os_str()); true }
            _ => return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
        };
        if comps.next() != Some(Component::RootDir) && !share_root { return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)); }
        root.push(Component::RootDir.as_os_str());
        Ok(Self { pinned_dirs: vec![Self::open_pinned_dir(&root)?], real_path: root })
    }
    fn clone_handle(&self) -> Result<Self, OpenErr> { Ok(Self { pinned_dirs: Self::clone_pinned(&self.pinned_dirs)?, real_path: self.real_path.clone() }) }
    fn open_child_dir(&self, name: &OsStr) -> Result<Self, OpenErr> {
        if name.is_empty() || name.encode_wide().any(|u| u == u16::from(b'/') || u == u16::from(b'\\')) { return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)); }
        let next = self.real_path.join(name);
        let child = Self::open_pinned_dir(&next)?;
        let mut pinned_dirs = Self::clone_pinned(&self.pinned_dirs)?;
        pinned_dirs.push(child);
        Ok(Self { pinned_dirs, real_path: next })
    }
    fn stat_dot_git(&self) -> Result<DotGitKind, WorktreeIoError> {
        let Some(h) = opt_open(Self::open_pinned(&self.real_path.join(".git"), FILE_READ_ATTRIBUTES))? else { return Ok(DotGitKind::Missing) };
        let meta = h.metadata().map_err(|_| WorktreeIoError::Io)?;
        if is_windows_reparse(&meta) { Err(WorktreeIoError::UnsafeSymlink) }
        else if meta.is_dir() { self.open_dot_git_dir()?; Ok(DotGitKind::Directory) }
        else if meta.is_file() { Ok(DotGitKind::RegularFile) } else { Err(WorktreeIoError::NotRegularFile) }
    }
    fn read_regular_file(&self, name: &str, max_bytes: usize) -> Result<Option<String>, WorktreeIoError> {
        let Some(file) = opt_open(Self::open_pinned(&self.real_path.join(name), GENERIC_READ))? else { return Ok(None) };
        let meta = file.metadata().map_err(|_| WorktreeIoError::Io)?;
        if is_windows_reparse(&meta) { Err(WorktreeIoError::UnsafeSymlink) }
        else if !meta.is_file() { Err(WorktreeIoError::NotRegularFile) }
        else if meta.len() > max_bytes as u64 { Err(WorktreeIoError::InvalidMetadata) }
        else { read_bounded_utf8(file, meta.len() as usize, max_bytes).map(Some) }
    }
    fn same_dir(&self, other: &Self) -> Result<bool, WorktreeIoError> {
        Ok(windows_file_id(self.pinned_dirs.last().ok_or(WorktreeIoError::InvalidMetadata)?)?
            == windows_file_id(other.pinned_dirs.last().ok_or(WorktreeIoError::InvalidMetadata)?)?)
    }
    fn pop_parent(&self) -> Result<Option<Self>, OpenErr> {
        let mut real_path = self.real_path.clone();
        if self.pinned_dirs.len() <= 1 || !real_path.pop() { return Ok(None); }
        Ok(Some(Self { pinned_dirs: Self::clone_pinned(&self.pinned_dirs[..self.pinned_dirs.len() - 1])?, real_path }))
    }
}

#[cfg(all(not(unix), not(windows)))]
impl DirHandle {
    fn open_target_root(target: &Path) -> Result<Self, OpenErr> {
        let mut root = PathBuf::new();
        for comp in target.components() {
            match comp { Component::Prefix(p) => root.push(p.as_os_str()), Component::RootDir => { root.push(Component::RootDir.as_os_str()); break; } _ => break }
        }
        Ok(Self { real_path: root })
    }
    fn clone_handle(&self) -> Result<Self, OpenErr> { Ok(Self { real_path: self.real_path.clone() }) }
    fn stat_dot_git(&self) -> Result<DotGitKind, WorktreeIoError> {
        let Some(m) = lstat_opt(&self.real_path.join(".git"))? else { return Ok(DotGitKind::Missing) };
        if m.file_type().is_symlink() { Err(WorktreeIoError::UnsafeSymlink) }
        else if m.file_type().is_dir() { self.open_dot_git_dir()?; Ok(DotGitKind::Directory) }
        else if m.file_type().is_file() { Ok(DotGitKind::RegularFile) } else { Err(WorktreeIoError::NotRegularFile) }
    }
    fn same_dir(&self, other: &Self) -> Result<bool, WorktreeIoError> { Ok(canonical_or_norm(&self.real_path) == canonical_or_norm(&other.real_path)) }
    fn open_child_dir(&self, name: &OsStr) -> Result<Self, OpenErr> {
        let next = self.real_path.join(name);
        let Some(m) = lstat_opt(&next).map_err(OpenErr::Io)? else { return Err(OpenErr::NotFound) };
        if m.file_type().is_symlink() { Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink)) }
        else if !m.file_type().is_dir() { Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)) } else { Ok(Self { real_path: next }) }
    }
    fn read_regular_file(&self, name: &str, max_bytes: usize) -> Result<Option<String>, WorktreeIoError> {
        let path = self.real_path.join(name);
        let Some(m) = lstat_opt(&path)? else { return Ok(None) };
        if m.file_type().is_symlink() { return Err(WorktreeIoError::UnsafeSymlink); }
        if !m.file_type().is_file() { return Err(WorktreeIoError::NotRegularFile); }
        if m.len() > max_bytes as u64 { return Err(WorktreeIoError::InvalidMetadata); }
        let file = File::open(&path).map_err(|_| WorktreeIoError::Io)?;
        if !file.metadata().map_err(|_| WorktreeIoError::Io)?.file_type().is_file() { return Err(WorktreeIoError::NotRegularFile); }
        read_bounded_utf8(file, m.len() as usize, max_bytes).map(Some)
    }
}

impl DirHandle {
    fn open_dot_git_dir(&self) -> Result<(), WorktreeIoError> {
        self.open_child_dir(OsStr::new(".git")).map(|_| ()).map_err(|e| match e { OpenErr::NotFound => WorktreeIoError::Io, OpenErr::Io(err) => err })
    }
    #[cfg(not(windows))]
    fn pop_parent(&self) -> Result<Option<Self>, OpenErr> {
        self.real_path.parent().filter(|p| *p != self.real_path).map_or(Ok(None), |p| Self::open_from_root(p).map(Some))
    }
    fn open_from_root(path: &Path) -> Result<Self, OpenErr> {
        if !path.is_absolute() { return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)); }
        let mut dir = Self::open_target_root(path)?;
        for comp in path.components() {
            match comp {
                Component::RootDir => {}
                #[cfg(not(unix))] Component::Prefix(_) => {}
                Component::Normal(seg) => dir = dir.open_child_dir(seg)?,
                _ => return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
            }
        }
        Ok(dir)
    }
    fn open_start(path: &Path) -> Result<StartDir, WorktreeIoError> {
        let Some(meta) = lstat_opt(path)? else { return Ok(StartDir::Missing) };
        if is_symlink_or_reparse(&meta) { return Err(WorktreeIoError::UnsafeSymlink); }
        if !meta.file_type().is_dir() { return Ok(StartDir::NotDir); }
        // Canonicalize the starting path once to resolve legitimate OS prefixes (e.g. macOS /var -> /private/var).
        let real_path = match fs::canonicalize(path) {
            Ok(p) => p,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(StartDir::Missing),
            Err(_) => return Err(WorktreeIoError::Io),
        };
        Ok(opt_open(Self::open_from_root(&real_path))?.map_or(StartDir::Missing, StartDir::Dir))
    }
    fn open_relative_dir(&self, raw_target: &str) -> Result<Self, OpenErr> {
        let target = crate::strip_windows_verbatim_drive(raw_target.trim());
        if target.is_empty() || target.chars().any(char::is_control) { return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)); }
        let target_path = Path::new(target);
        let mut cur = if target_path.is_absolute() { Self::open_target_root(target_path)? } else { self.clone_handle()? };
        for comp in target_path.components() {
            match comp {
                Component::CurDir => {}
                Component::RootDir if target_path.is_absolute() => {}
                #[cfg(not(unix))] Component::Prefix(_) if target_path.is_absolute() => {}
                Component::RootDir | Component::Prefix(_) => return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
                Component::ParentDir => cur = cur.pop_parent()?.ok_or(OpenErr::Io(WorktreeIoError::InvalidMetadata))?,
                Component::Normal(seg) => cur = cur.open_child_dir(seg)?,
            }
        }
        Ok(cur)
    }
    fn parent(&self) -> Result<Option<Self>, WorktreeIoError> {
        match self.pop_parent() { Ok(v) => Ok(v), Err(OpenErr::NotFound) => Ok(None), Err(OpenErr::Io(e)) => Err(e) }
    }
}

fn read_bounded_utf8(file: File, hint_len: usize, max_bytes: usize) -> Result<String, WorktreeIoError> {
    let mut buf = Vec::with_capacity(hint_len.min(max_bytes));
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).map_err(|_| WorktreeIoError::Io)?;
    if buf.len() > max_bytes { Err(WorktreeIoError::InvalidMetadata) } else { String::from_utf8(buf).map_err(|_| WorktreeIoError::InvalidMetadata) }
}
fn canonical_or_norm(path: &Path) -> String {
    fs::canonicalize(path).ok().and_then(|p| p.to_str().and_then(normalize_workspace_key))
        .or_else(|| path.to_str().and_then(normalize_workspace_key))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}
fn parse_git_file_target_str(content: &str) -> Result<&str, WorktreeIoError> {
    let raw = content.lines().next().and_then(|l| l.strip_prefix("gitdir:")).ok_or(WorktreeIoError::InvalidMetadata)?.trim();
    let target = crate::strip_windows_verbatim_drive(raw);
    if target.is_empty() || target.chars().any(char::is_control) { return Err(WorktreeIoError::InvalidMetadata); }
    Ok(target)
}
fn is_dangling_worktree_target(target: &str) -> bool {
    let segs: Vec<&str> = target.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let n = segs.len();
    n >= 3 && segs[n - 3] == ".git" && segs[n - 2] == "worktrees"
        && !matches!(segs[n - 1], "." | "..") && !segs[..n - 2].contains(&"modules")
}
fn parse_gitdir_backlink_parent(raw: &str) -> Option<&str> {
    let trimmed = crate::strip_windows_verbatim_drive(raw.trim());
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.ends_with(['/', '\\']) { return None; }
    let Some(idx) = trimmed.rfind(['/', '\\']) else { return (trimmed == ".git").then_some(".") };
    if &trimmed[idx + 1..] != ".git" { return None; }
    let parent = &trimmed[..idx];
    if parent.is_empty() { return Some("/"); }
    let b = parent.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' { return Some(&trimmed[..idx + 1]); }
    Some(parent)
}
fn strip_ini_comment(line: &str) -> &str {
    let (mut quoted, mut esc) = (false, false);
    for (i, ch) in line.char_indices() {
        if esc { esc = false; continue; }
        match ch { '\\' if quoted => esc = true, '"' => quoted = !quoted, '#' | ';' if !quoted => return &line[..i], _ => {} }
    }
    line
}
fn is_bare_git_config(config: &str) -> bool {
    let (mut in_core, mut bare) = (false, false);
    for raw in config.strip_prefix('\u{feff}').unwrap_or(config).lines() {
        let mut line = strip_ini_comment(raw).trim();
        if let Some(rest) = line.strip_prefix('[') {
            let Some(end) = rest.find(']') else { continue };
            in_core = rest[..end].trim().eq_ignore_ascii_case("core");
            line = rest[end + 1..].trim();
        }
        if !in_core || line.is_empty() { continue; }
        let (key, val) = line.split_once('=').map_or((line, None), |(k, v)| (k.trim(), Some(v)));
        if !key.eq_ignore_ascii_case("bare") { continue; }
        let Some(raw_val) = val else { bare = true; continue; };
        let (mut unq, mut quoted, mut esc) = (String::with_capacity(raw_val.len()), false, false);
        for ch in raw_val.trim().chars() {
            match ch { _ if esc => { unq.push(ch); esc = false; } '\\' if quoted => esc = true, '"' => quoted = !quoted, _ => unq.push(ch) }
        }
        match unq.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" => bare = true,
            "" | "false" | "no" | "off" => bare = false,
            other => if let Ok(n) = other.parse::<i64>() { bare = n != 0; },
        }
    }
    bare
}

fn inspect_dot_git_at(ancestor: &DirHandle, is_direct: bool) -> Result<GitCheckoutKind, WorktreeIoError> {
    match ancestor.stat_dot_git()? {
        DotGitKind::Missing => return Ok(GitCheckoutKind::None),
        DotGitKind::Directory => return Ok(GitCheckoutKind::Standalone),
        DotGitKind::RegularFile => {}
    }
    let content = ancestor.read_regular_file(".git", MAX_GIT_META_BYTES)?.ok_or(WorktreeIoError::Io)?;
    let target = parse_git_file_target_str(&content)?;
    let Some(git_dir) = opt_open(ancestor.open_relative_dir(target))? else {
        return Ok(if is_direct && is_dangling_worktree_target(target) {
            GitCheckoutKind::DanglingLinkedWorktree
        } else if is_direct { GitCheckoutKind::Standalone } else { GitCheckoutKind::None });
    };
    let Some(common_raw) = git_dir.read_regular_file("commondir", MAX_GIT_META_BYTES)? else { return Ok(GitCheckoutKind::Standalone) };
    let Some(common_dir) = opt_open(git_dir.open_relative_dir(common_raw.trim()))? else { return Ok(GitCheckoutKind::Standalone) };
    let Some(wt_name) = git_dir.real_path.file_name() else { return Ok(GitCheckoutKind::Standalone) };
    let Some(wt_parent) = opt_open(common_dir.open_child_dir(OsStr::new("worktrees")))? else { return Ok(GitCheckoutKind::Standalone) };
    let Some(registered) = opt_open(wt_parent.open_child_dir(wt_name))? else { return Ok(GitCheckoutKind::Standalone) };
    if !git_dir.same_dir(&registered)? { return Ok(GitCheckoutKind::Standalone); }
    let Some(back_raw) = git_dir.read_regular_file("gitdir", MAX_GIT_META_BYTES)? else { return Ok(GitCheckoutKind::Standalone) };
    let Some(back_str) = parse_gitdir_backlink_parent(&back_raw) else { return Ok(GitCheckoutKind::Standalone) };
    let Some(back_parent) = opt_open(git_dir.open_relative_dir(back_str))? else { return Ok(GitCheckoutKind::Standalone) };
    if !back_parent.same_dir(ancestor)? { return Ok(GitCheckoutKind::Standalone); }
    let is_dot_git = common_dir.real_path.file_name() == Some(OsStr::new(".git"));
    let is_bare = is_dot_git
        && common_dir.read_regular_file("config", MAX_GIT_CONFIG_BYTES)?.as_deref().is_some_and(is_bare_git_config);
    let main_repo_root = if is_dot_git && !is_bare
        && let Some(main_root) = common_dir.real_path.parent()
        && let Some(main_dir) = opt_open(DirHandle::open_from_root(main_root))?
        && !main_dir.same_dir(ancestor)?
    { Some(canonical_or_norm(main_root)) } else { None };
    Ok(GitCheckoutKind::LinkedWorktree { main_repo_root })
}

fn step_crossed_ephemeral(seg: Option<&OsStr>, crossed: &mut bool, prev_was_worktrees: &mut bool) {
    *crossed |= seg == Some(OsStr::new(".worktrees"))
        || (*prev_was_worktrees && matches!(seg.and_then(OsStr::to_str), Some(".claude" | ".t3" | ".codex")));
    *prev_was_worktrees = seg == Some(OsStr::new("worktrees"));
}

fn inspect_git_checkout_inner(path: &Path, max_levels: usize) -> Result<GitCheckoutKind, WorktreeIoError> {
    let Some(norm) = path.to_str().and_then(normalize_workspace_key) else { return Err(WorktreeIoError::InvalidMetadata) };
    let host_path = Path::new(&norm);
    if !host_path.is_absolute() { return Ok(GitCheckoutKind::None); }
    let (mut anc, mut start) = (host_path, None);
    let (mut crossed_ephemeral, mut prev_was_worktrees) = (false, false);
    for step in 0..=max_levels {
        match DirHandle::open_start(anc)? {
            StartDir::Dir(dir) => { start = Some((dir, step)); break; }
            StartDir::NotDir => return Ok(GitCheckoutKind::None),
            StartDir::Missing => {}
        }
        step_crossed_ephemeral(anc.file_name(), &mut crossed_ephemeral, &mut prev_was_worktrees);
        let Some(p) = anc.parent().filter(|p| *p != anc) else { break };
        anc = p;
    }
    let Some((mut cur, levels_walked)) = start else { return Ok(GitCheckoutKind::None) };
    for level in levels_walked..=max_levels {
        match inspect_dot_git_at(&cur, level == 0)? {
            GitCheckoutKind::None => {}
            found @ (GitCheckoutKind::LinkedWorktree { .. } | GitCheckoutKind::DanglingLinkedWorktree) => return Ok(found),
            GitCheckoutKind::Standalone => return Ok(if !crossed_ephemeral { GitCheckoutKind::Standalone } else { GitCheckoutKind::None }),
        }
        if level == max_levels { break; }
        step_crossed_ephemeral(cur.real_path.file_name(), &mut crossed_ephemeral, &mut prev_was_worktrees);
        let Some(parent) = cur.parent()? else { break };
        cur = parent;
    }
    Ok(GitCheckoutKind::None)
}
pub fn inspect_git_checkout(path: &Path) -> Result<GitCheckoutKind, WorktreeIoError> { inspect_git_checkout_inner(path, MAX_ANCESTOR_LEVELS) }
pub fn inspect_git_checkout_direct(path: &Path) -> Result<GitCheckoutKind, WorktreeIoError> { inspect_git_checkout_inner(path, 0) }
pub fn resolve_live_linked_worktree(path: &Path) -> Option<String> {
    match inspect_git_checkout(path) { Ok(GitCheckoutKind::LinkedWorktree { main_repo_root }) => main_repo_root, _ => None }
}
pub fn is_linked_git_worktree_dir(path: &Path) -> bool {
    matches!(inspect_git_checkout_direct(path), Ok(GitCheckoutKind::LinkedWorktree { .. } | GitCheckoutKind::DanglingLinkedWorktree))
}
pub fn is_standalone_git_repo_dir(path: &Path) -> bool { matches!(inspect_git_checkout_direct(path), Ok(GitCheckoutKind::Standalone)) }

pub fn workspace_basename(path: &str) -> Option<&str> {
    let stripped = crate::strip_windows_verbatim_drive(path.trim()).trim_end_matches(['/', '\\']);
    if stripped.is_empty() { return None; }
    let b = stripped.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' { return None; }
    let base = stripped.rsplit(['/', '\\']).next()?;
    (!base.is_empty() && !matches!(base, "." | "..")).then_some(base)
}

fn split_normalized_path(norm: &str) -> Option<(&str, char, Vec<&str>)> {
    if let Some(rest) = norm.strip_prefix('/') { return Some(("/", '/', rest.split('/').filter(|s| !s.is_empty()).collect())); }
    let b = norm.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
        .then(|| (&norm[..3], b[2] as char, norm[3..].split(['/', '\\']).filter(|s| !s.is_empty()).collect()))
}
fn is_filesystem_root(path: &str) -> bool { split_normalized_path(path).is_some_and(|(_, _, segs)| segs.is_empty()) }
fn parse_ephemeral_path(norm: &str) -> Option<(EphemeralKind, String, char, Vec<&str>)> {
    let (root, sep, segs) = split_normalized_path(norm)?;
    for i in 0..segs.len() {
        let (kind, after_start) = match segs[i] {
            ".claude" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::Claude, i + 2),
            ".t3" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::T3, i + 2),
            ".codex" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::Codex, i + 2),
            ".worktrees" => (EphemeralKind::DotWorktrees, i + 1),
            _ => continue,
        };
        if after_start < segs.len() {
            let prefix = if i == 0 { root.to_owned() } else { format!("{root}{}", segs[..i].join(&sep.to_string())) };
            return Some((kind, prefix, sep, segs[after_start..].to_vec()));
        }
    }
    None
}
pub fn is_ephemeral_worktree_path(raw: &str) -> bool {
    normalize_workspace_key(raw).as_deref().is_some_and(|norm| parse_ephemeral_path(norm).is_some())
}
fn dir_identity(norm: &str) -> DirIdentity {
    #[cfg(unix)]
    if let Ok(meta) = fs::metadata(norm) && meta.is_dir() { return DirIdentity::Unix(meta.dev(), meta.ino()); }
    DirIdentity::Path(canonical_or_norm(Path::new(norm)))
}
fn find_matching_known_root(target: &str, known_roots: &[String]) -> Option<String> {
    known_roots.iter().find(|r| r.as_str() == target)
        .or_else(|| { let id = dir_identity(target); known_roots.iter().find(|r| dir_identity(r) == id) }).cloned()
}
fn is_credible_repo(path: &str, known: &[String]) -> bool {
    find_matching_known_root(path, known).is_some() || is_standalone_git_repo_dir(Path::new(path))
}
fn dedup_repo_matches(entries: impl IntoIterator<Item = (DirIdentity, String)>) -> RepoMatch {
    let mut seen: Vec<(DirIdentity, String)> = Vec::new();
    for (id, spelling) in entries {
        if !seen.iter().any(|(existing, _)| *existing == id) { seen.push((id, spelling)); }
    }
    match seen.len() { 1 => RepoMatch::Unique(seen.swap_remove(0).1), n if n > 1 => RepoMatch::Ambiguous, _ => RepoMatch::None }
}

fn match_repo_name(repo: &str, known_roots: &[String], home_hints: &[&str], sep: char) -> RepoMatch {
    let known_iter = known_roots.iter().filter(|r| workspace_basename(r) == Some(repo)).map(|r| (dir_identity(r), r.clone()));
    if let m @ (RepoMatch::Unique(_) | RepoMatch::Ambiguous) = dedup_repo_matches(known_iter) { return m; }
    let std_iter = home_hints.iter().copied().filter(|h| !h.is_empty() && !is_filesystem_root(h))
        .flat_map(|h| STANDARD_REPO_DIRS.into_iter().map(move |d| format!("{h}{sep}{d}{sep}{repo}")))
        .chain(std::iter::once(format!("/projects/{repo}")))
        .filter_map(|raw| normalize_workspace_key(&raw))
        .filter(|cand| is_standalone_git_repo_dir(Path::new(cand)))
        .map(|cand| (dir_identity(&cand), canonical_or_norm(Path::new(&cand))));
    dedup_repo_matches(std_iter)
}

fn resolve_workspace_path_inner(raw: &str, known_roots: &[String], env_homes: &[String]) -> ResolvedWorkspace {
    let Some(norm) = normalize_workspace_key(raw) else { return ResolvedWorkspace::Canonical(raw.trim().to_owned()) };
    let known: Vec<String> = known_roots.iter().filter_map(|r| normalize_workspace_key(r)).collect();
    let prefer = |t: &str| find_matching_known_root(t, &known).unwrap_or_else(|| canonical_or_norm(Path::new(t)));
    match inspect_git_checkout(Path::new(&norm)) {
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: Some(main) }) => return ResolvedWorkspace::Canonical(prefer(&main)),
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: None } | GitCheckoutKind::DanglingLinkedWorktree) => return ResolvedWorkspace::LinkedWithoutParent,
        Ok(GitCheckoutKind::Standalone) => return ResolvedWorkspace::Canonical(norm),
        Err(err) => return ResolvedWorkspace::InspectionError(err),
        Ok(GitCheckoutKind::None) => {}
    }
    let Some((kind, prefix, sep, after)) = parse_ephemeral_path(&norm) else { return ResolvedWorkspace::Canonical(norm) };
    let valid_prefix = !prefix.is_empty() && !is_filesystem_root(&prefix);
    match kind {
        EphemeralKind::Claude if valid_prefix && is_credible_repo(&prefix, &known) => ResolvedWorkspace::Canonical(prefer(&prefix)),
        EphemeralKind::Claude => ResolvedWorkspace::UnresolvedEphemeral,
        EphemeralKind::DotWorktrees => {
            if valid_prefix && is_credible_repo(&prefix, &known) { return ResolvedWorkspace::Canonical(prefer(&prefix)); }
            if after.len() < 2 { return ResolvedWorkspace::UnresolvedEphemeral; }
            let repo = after[0];
            if valid_prefix && let Some(cand) = normalize_workspace_key(&format!("{prefix}{sep}{repo}")) && is_credible_repo(&cand, &known) { return ResolvedWorkspace::Canonical(prefer(&cand)); }
            let mut hints = vec![prefix.as_str()];
            hints.extend(env_homes.iter().map(String::as_str).filter(|h| *h != prefix.as_str()));
            match_repo_name(repo, &known, &hints, sep).into_workspace()
        }
        EphemeralKind::T3 if after.len() >= 2 && after[1].starts_with("t3-") && after[1].len() > 3 => match_repo_name(after[0], &known, &[prefix.as_str()], sep).into_workspace(),
        EphemeralKind::T3 => ResolvedWorkspace::UnresolvedEphemeral,
        EphemeralKind::Codex => {
            let Some(&first) = after.first() else { return ResolvedWorkspace::UnresolvedEphemeral };
            let m0 = match_repo_name(first, &known, &[prefix.as_str()], sep);
            let m1 = after.get(1).map_or(RepoMatch::None, |s| match_repo_name(s, &known, &[prefix.as_str()], sep));
            match (m0, m1) {
                (RepoMatch::Ambiguous, _) | (_, RepoMatch::Ambiguous) | (RepoMatch::None, RepoMatch::None) => ResolvedWorkspace::UnresolvedEphemeral,
                (RepoMatch::Unique(a), RepoMatch::Unique(b)) if dir_identity(&a) == dir_identity(&b) => ResolvedWorkspace::Canonical(a),
                (RepoMatch::Unique(_), RepoMatch::Unique(_)) => ResolvedWorkspace::UnresolvedEphemeral,
                (RepoMatch::Unique(m), RepoMatch::None) | (RepoMatch::None, RepoMatch::Unique(m)) => ResolvedWorkspace::Canonical(m),
            }
        }
    }
}

/// Seeds canonical known roots from live linked worktrees, standalone repos, and non-ephemeral paths.
pub fn collect_known_workspace_roots<'a>(roots: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for raw in roots {
        let Some(norm) = normalize_workspace_key(raw) else { continue };
        let candidate = match inspect_git_checkout(Path::new(&norm)) {
            Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: Some(main) }) => main,
            Ok(GitCheckoutKind::Standalone) => norm,
            Ok(GitCheckoutKind::None) if !is_ephemeral_worktree_path(&norm) => norm,
            _ => continue,
        };
        if seen.insert(candidate.clone()) { out.push(candidate); }
    }
    out
}

pub fn resolve_workspace_path(raw: &str, known_roots: &[String]) -> ResolvedWorkspace {
    let env_homes: Vec<String> = ["HOME", "USERPROFILE"]
        .into_iter().filter_map(|k| std::env::var(k).ok()).filter_map(|v| normalize_workspace_key(&v)).collect();
    resolve_workspace_path_inner(raw, known_roots, &env_homes)
}
#[cfg(test)]
#[path = "worktree_tests.rs"]
mod tests;
