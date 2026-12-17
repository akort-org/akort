// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only source adapter, run at admission off the writer: strict containment, a bounded walk that never
//! follows symlinks, a source fingerprint, and inert session transcripts.

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use akort_proto::v1::IssueCode;
use prost::Message;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat};
use sha2::{Digest, Sha256};

use crate::error::{Rejection, invalid, issue, not_found};

const MAX_DEPTH: usize = 32;
const MAX_ENTRIES: usize = 20_000;
const MAX_SESSION_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SESSION_TURNS: usize = 5_000;
const MAX_TURN_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceKind {
    Repo,
    Session,
}

impl SourceKind {
    pub(super) fn parse(kind: &str) -> Option<Self> {
        match kind {
            "repo" => Some(Self::Repo),
            "session" => Some(Self::Session),
            _ => None,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Session => "session",
        }
    }
}

/// Identity of a source as previewed; stage and commit refuse once it no longer matches.
#[derive(Clone, PartialEq, Message)]
pub(super) struct Fingerprint {
    #[prost(uint64, tag = "1")]
    pub dev: u64,
    #[prost(uint64, tag = "2")]
    pub ino: u64,
    #[prost(int64, tag = "3")]
    pub mtime_ns: i64,
    #[prost(uint64, tag = "4")]
    pub size: u64,
    #[prost(string, tag = "5")]
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionTurn {
    pub assistant: bool,
    pub text: String,
}

pub(super) struct Scan {
    pub path: String,
    pub fingerprint: Fingerprint,
    pub turns: Vec<SessionTurn>,
}

/// Why a path failed containment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uncontained {
    Invalid,
    Missing,
}

/// The one containment rule for a source or bound repo root: absolute, no `.`/`..`, already canonical (no
/// symlinked component), existing, and disjoint from the daemon state dir.
pub fn contained_path(given: &Path, state_dir: &Path) -> Result<PathBuf, Uncontained> {
    if given.as_os_str().is_empty()
        || !given.is_absolute()
        || given
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(Uncontained::Invalid);
    }
    let canonical = match fs::canonicalize(given) {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(Uncontained::Missing),
        Err(_) => return Err(Uncontained::Invalid),
    };
    if canonical != given {
        return Err(Uncontained::Invalid);
    }
    let state = fs::canonicalize(state_dir).map_err(|_| Uncontained::Invalid)?;
    if canonical.starts_with(&state) || state.starts_with(&canonical) {
        return Err(Uncontained::Invalid);
    }
    Ok(canonical)
}

/// [`contained_path`] that is also a git work tree root.
pub fn contained_repo(given: &Path, state_dir: &Path) -> Result<PathBuf, Uncontained> {
    let root = contained_path(given, state_dir)?;
    let is_dir = fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir());
    if !is_dir || fs::symlink_metadata(root.join(".git")).is_err() {
        return Err(Uncontained::Invalid);
    }
    Ok(root)
}

fn rejected(reason: Uncontained) -> Rejection {
    match reason {
        Uncontained::Invalid => invalid(),
        Uncontained::Missing => not_found(),
    }
}

pub(super) fn scan(kind: SourceKind, raw: &str, state_dir: &Path) -> Result<Scan, Rejection> {
    #[cfg(test)]
    hooks::record_scan(raw);
    let given = Path::new(raw);
    let path = match kind {
        SourceKind::Repo => contained_repo(given, state_dir),
        SourceKind::Session => contained_path(given, state_dir),
    }
    .map_err(rejected)?;
    let checked = fs::symlink_metadata(&path).map_err(|_| invalid())?;
    #[cfg(test)]
    hooks::before_open();
    let (source, stat) = open_source(kind, &path)?;
    if (stat.st_dev, stat.st_ino) != (checked.dev(), checked.ino()) {
        return Err(invalid());
    }
    let (digest, turns) = match kind {
        SourceKind::Repo => (walk(source, &path)?, Vec::new()),
        SourceKind::Session => read_session(source, stat.st_size as u64)?,
    };
    Ok(Scan {
        path: path.to_str().ok_or_else(invalid)?.to_owned(),
        fingerprint: fingerprint(&stat, digest),
        turns,
    })
}

/// O(1) re-check inside the writer that the root is still the inode the admission scan fingerprinted.
pub(super) fn unchanged(kind: SourceKind, path: &str, expected: &Fingerprint) -> bool {
    open_source(kind, Path::new(path))
        .is_ok_and(|(_, stat)| fingerprint(&stat, expected.digest.clone()) == *expected)
}

/// Opens the source without following a symlink in any component; a repo must be a directory, a session a file.
fn open_source(kind: SourceKind, path: &Path) -> Result<(OwnedFd, Stat), Rejection> {
    let fd = match kind {
        SourceKind::Repo => crate::docs::open_root(path).map_err(|_| invalid())?,
        SourceKind::Session => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(invalid());
            };
            let dir = crate::docs::open_root(parent).map_err(|_| invalid())?;
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(|_| invalid())?
        }
    };
    let stat = rustix::fs::fstat(&fd).map_err(|_| invalid())?;
    let expected = match kind {
        SourceKind::Repo => FileType::Directory,
        SourceKind::Session => FileType::RegularFile,
    };
    if FileType::from_raw_mode(stat.st_mode) != expected {
        return Err(invalid());
    }
    Ok((fd, stat))
}

fn fingerprint(stat: &Stat, digest: String) -> Fingerprint {
    Fingerprint {
        dev: stat.st_dev,
        ino: stat.st_ino,
        mtime_ns: stat.st_mtime * 1_000_000_000 + stat.st_mtime_nsec as i64,
        size: stat.st_size as u64,
        digest,
    }
}

/// Tree-shape digest (paths and entry types, `.git` excluded), walked by fd-relative `openat` without following links.
fn walk(root_fd: OwnedFd, root: &Path) -> Result<String, Rejection> {
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut stack = vec![(root_fd, PathBuf::new(), 0usize)];
    let mut entries = Vec::new();
    while let Some((dir, prefix, depth)) = stack.pop() {
        for entry in rustix::fs::Dir::read_from(&dir).map_err(|_| invalid())? {
            let entry = entry.map_err(|_| invalid())?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            if entries.len() == MAX_ENTRIES {
                return Err(issue(IssueCode::SliceTooLarge));
            }
            let relative = prefix.join(OsStr::from_bytes(name.to_bytes()));
            let stat =
                rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| invalid())?;
            let tag = match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => {
                    let target =
                        rustix::fs::readlinkat(&dir, name, Vec::new()).map_err(|_| invalid())?;
                    let target = Path::new(OsStr::from_bytes(target.to_bytes()));
                    if !link_stays_inside(root, &prefix, target) {
                        return Err(invalid());
                    }
                    'l'
                }
                FileType::Directory => {
                    if name == c".git" {
                        continue;
                    }
                    if depth + 1 > MAX_DEPTH {
                        return Err(issue(IssueCode::SliceTooLarge));
                    }
                    let child = rustix::fs::openat(&dir, name, dir_flags, Mode::empty())
                        .map_err(|_| invalid())?;
                    stack.push((child, relative.clone(), depth + 1));
                    'd'
                }
                _ => 'f',
            };
            entries.push((relative.to_string_lossy().into_owned(), tag));
        }
    }
    entries.sort();
    let mut hasher = Sha256::new();
    for (path, tag) in &entries {
        hasher.update(path.as_bytes());
        hasher.update([0, *tag as u8, b'\n']);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Lexically resolves a symlink found under `root/prefix`; it is never followed, only refused if it leaves `root`.
fn link_stays_inside(root: &Path, prefix: &Path, target: &Path) -> bool {
    let mut resolved = if target.is_absolute() {
        PathBuf::new()
    } else {
        root.join(prefix)
    };
    for component in target.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    resolved.starts_with(root)
}

fn read_session(source: OwnedFd, len: u64) -> Result<(String, Vec<SessionTurn>), Rejection> {
    if len > MAX_SESSION_BYTES {
        return Err(issue(IssueCode::SliceTooLarge));
    }
    let mut bytes = Vec::new();
    fs::File::from(source)
        .take(MAX_SESSION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX_SESSION_BYTES {
        return Err(issue(IssueCode::SliceTooLarge));
    }
    let digest = hex::encode(Sha256::digest(&bytes));
    Ok((digest, parse_session(&bytes)?))
}

/// JSON Lines of `{role|type, content}` or `{type, message: {role, content}}`; only user and assistant text is
/// kept, every line must be a JSON object, and a transcript with no text is refused.
fn parse_session(bytes: &[u8]) -> Result<Vec<SessionTurn>, Rejection> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut turns = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line).map_err(|_| invalid())?;
        if !value.is_object() {
            return Err(invalid());
        }
        let message = value.get("message").unwrap_or(&value);
        let role = message
            .get("role")
            .or_else(|| value.get("type"))
            .and_then(serde_json::Value::as_str);
        let assistant = match role {
            Some("user") => false,
            Some("assistant") => true,
            _ => continue,
        };
        let text = content_text(message.get("content"));
        if text.trim().is_empty() {
            continue;
        }
        if turns.len() == MAX_SESSION_TURNS {
            return Err(issue(IssueCode::SliceTooLarge));
        }
        turns.push(SessionTurn {
            assistant,
            text: clip(text, MAX_TURN_BYTES),
        });
    }
    if turns.is_empty() {
        return Err(invalid());
    }
    Ok(turns)
}

fn content_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;
    use std::sync::Mutex;

    static SCANNED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    pub(super) fn record_scan(raw: &str) {
        SCANNED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(raw.to_owned());
    }

    pub(crate) fn scanned(raw: &str) -> bool {
        SCANNED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|seen| seen == raw)
    }

    /// Runs `swap` on this thread once a scan has checked its source and before it opens it.
    pub(crate) fn on_before_open(swap: impl FnOnce() + 'static) {
        BEFORE_OPEN.with(|hook| *hook.borrow_mut() = Some(Box::new(swap)));
    }

    pub(super) fn before_open() {
        if let Some(swap) = BEFORE_OPEN.with(|hook| hook.borrow_mut().take()) {
            swap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::session_store::test_support::TempDir;

    #[test]
    fn a_session_swapped_for_a_symlink_after_its_checks_is_never_read() {
        let state = TempDir::new("import-race-state");
        let source = TempDir::new("import-race-src");
        let secret = state.0.join("secret.jsonl");
        fs::write(
            &secret,
            "{\"role\":\"user\",\"content\":\"state-dir secret\"}\n",
        )
        .unwrap();
        let session = fs::canonicalize(&source.0).unwrap().join("session.jsonl");
        fs::write(&session, "{\"role\":\"user\",\"content\":\"checked\"}\n").unwrap();
        let (swapped, target) = (session.clone(), secret.clone());
        hooks::on_before_open(move || {
            fs::remove_file(&swapped).unwrap();
            std::os::unix::fs::symlink(&target, &swapped).unwrap();
        });
        let scanned = scan(SourceKind::Session, session.to_str().unwrap(), &state.0);
        let leaked = scanned
            .as_ref()
            .is_ok_and(|scan| scan.turns.iter().any(|turn| turn.text.contains("secret")));
        assert!(!leaked, "the swapped-in symlink target was read");
        assert!(
            scanned.is_err(),
            "a source swapped after its checks is refused"
        );
    }

    #[test]
    fn a_repo_swapped_for_another_tree_after_its_checks_is_never_walked() {
        let state = TempDir::new("import-race-repo-state");
        let parent = TempDir::new("import-race-repo-src");
        let root = fs::canonicalize(&parent.0).unwrap().join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        let (swapped, moved) = (root.clone(), parent.0.join("moved"));
        hooks::on_before_open(move || {
            fs::rename(&swapped, &moved).unwrap();
            fs::create_dir_all(swapped.join(".git")).unwrap();
            fs::write(swapped.join("planted"), "x").unwrap();
        });
        let scanned = scan(SourceKind::Repo, root.to_str().unwrap(), &state.0);
        assert!(
            scanned.is_err(),
            "a root replaced after its checks must not be fingerprinted as the checked one"
        );
    }

    #[test]
    fn the_scan_hook_sees_a_direct_scan() {
        let state = TempDir::new("import-hook-state");
        let raw = "/nonexistent/akort-import-hook-probe";
        let _ = scan(SourceKind::Repo, raw, &state.0);
        assert!(hooks::scanned(raw));
    }
}
