// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only source adapter, run at admission off the writer: strict containment, an O(1) root
//! identity for repos and directories, a content digest for sessions, and inert session transcripts.

use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use akort_host_fs::worktree::{GitCheckoutKind, inspect_git_checkout, is_agent_scratch_workspace};
use akort_proto::v1::IssueCode;
use prost::Message;
#[cfg(unix)]
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat};
use sha2::{Digest, Sha256};

use super::snapshots::MigrationPlan;
use crate::error::{Rejection, invalid, issue, not_found};

pub use super::snapshots::scan_and_load_snapshot;
pub use crate::fsutil::{
    Uncontained, contained_dir, contained_path, contained_repo, strip_windows_verbatim,
};

const MAX_SESSION_BYTES: u64 = 8 * 1024 * 1024;
pub(super) const MAX_SESSION_TURNS: usize = 5_000;
pub(super) const MAX_TURN_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Repo,
    Dir,
    Session,
    T3Code,
    ClaudeCode,
    Codex,
}

impl SourceKind {
    #[doc(hidden)]
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "repo" => Some(Self::Repo),
            "dir" => Some(Self::Dir),
            "session" => Some(Self::Session),
            "t3_code" => Some(Self::T3Code),
            "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Dir => "dir",
            Self::Session => "session",
            Self::T3Code => "t3_code",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    #[doc(hidden)]
    pub fn is_snapshot(self) -> bool {
        matches!(self, Self::T3Code | Self::ClaudeCode | Self::Codex)
    }
}

/// Identity of a source as previewed; stage and commit refuse once it no longer matches.
#[derive(Clone, PartialEq, Message)]
pub struct Fingerprint {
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

impl Fingerprint {
    /// A live directory's `mtime_ns` and `size` move with every child write, so repos and dirs compare identity only.
    pub(super) fn same_source(&self, kind: SourceKind, other: &Self) -> bool {
        match kind {
            SourceKind::Repo | SourceKind::Dir => {
                (self.dev, self.ino, &self.digest) == (other.dev, other.ino, &other.digest)
            }
            _ => self == other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTurn {
    pub assistant: bool,
    pub text: String,
    pub scrubbed: bool,
}

/// One importable (or explicitly skipped) unit of a snapshot: a project, thread, MCP server or preference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedItem {
    pub source_path: String,
    pub skipped: bool,
}

#[derive(Clone)]
pub struct Scan {
    pub path: String,
    pub resolved_workspace_root: Option<String>,
    pub resolved_fingerprint: Option<Fingerprint>,
    pub fingerprint: Fingerprint,
    pub turns: Vec<SessionTurn>,
    pub items: Vec<ScannedItem>,
    pub migration: Option<MigrationPlan>,
}

pub(super) fn rejected(reason: Uncontained) -> Rejection {
    match reason {
        Uncontained::Invalid => invalid(),
        Uncontained::Missing => not_found(),
    }
}

const SCRATCH_WORKSPACE_REJECTED: &str =
    "Agent scratch directories cannot be imported as workspaces.";

/// The main repository of the linked worktree that holds `path`; a worktree without one is refused.
fn linked_main_repo(path: &Path) -> Result<Option<String>, Rejection> {
    match inspect_git_checkout(path) {
        Ok(GitCheckoutKind::Standalone | GitCheckoutKind::None) => Ok(None),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(main),
        }) => {
            if is_agent_scratch_workspace(&main) {
                tracing::warn!(
                    raw = %path.display(),
                    main_root = %main,
                    "rejecting direct import whose main repository is an agent scratch directory"
                );
                return Err(invalid().with_reason(SCRATCH_WORKSPACE_REJECTED));
            }
            tracing::debug!(
                raw = %path.display(),
                main_root = %main,
                "resolving direct linked worktree import target"
            );
            Ok(Some(main))
        }
        Ok(
            GitCheckoutKind::LinkedWorktree {
                main_repo_root: None,
            }
            | GitCheckoutKind::DanglingLinkedWorktree,
        ) => {
            tracing::warn!(
                raw = %path.display(),
                "rejecting direct import of parentless or dangling linked worktree"
            );
            Err(invalid())
        }
        Err(err) => {
            tracing::warn!(
                raw = %path.display(),
                ?err,
                "rejecting direct import after git checkout inspection error"
            );
            Err(invalid())
        }
    }
}

/// Resolves the import target `path` again: true when it still is bound to `dest`.
pub(super) fn resolves_to(path: &str, dest: &str) -> bool {
    if is_agent_scratch_workspace(path) || is_agent_scratch_workspace(dest) {
        return false;
    }
    match linked_main_repo(Path::new(path)) {
        Ok(Some(main)) => strip_windows_verbatim(Path::new(&main)) == Path::new(dest),
        Ok(None) => path == dest,
        Err(_) => false,
    }
}

fn contained_source(
    kind: SourceKind,
    raw: &str,
    state_dir: &Path,
) -> Result<(PathBuf, Option<String>), Rejection> {
    #[cfg(any(test, feature = "test-support"))]
    hooks::record_scan(raw);
    if matches!(kind, SourceKind::Repo | SourceKind::Dir) && is_agent_scratch_workspace(raw) {
        tracing::warn!(raw, "rejecting direct import of agent scratch directory");
        return Err(invalid().with_reason(SCRATCH_WORKSPACE_REJECTED));
    }
    let given = Path::new(raw);
    let path = match kind {
        SourceKind::Repo => contained_repo(given, state_dir),
        SourceKind::Dir => contained_dir(given, state_dir),
        _ => contained_path(given, state_dir),
    }
    .map_err(rejected)?;
    if matches!(kind, SourceKind::Repo | SourceKind::Dir) {
        if !path.to_str().is_some_and(akort_proto::is_repo_root_path) {
            return Err(invalid());
        }
        if path.to_str().is_some_and(is_agent_scratch_workspace) {
            tracing::warn!(
                raw,
                path = %path.display(),
                "rejecting direct import of agent scratch directory"
            );
            return Err(invalid().with_reason(SCRATCH_WORKSPACE_REJECTED));
        }
        let Some(main) = linked_main_repo(&path)? else {
            return Ok((path, None));
        };
        let parent = contained_repo(Path::new(&main), state_dir).map_err(rejected)?;
        let parent = parent.to_str().ok_or_else(invalid)?;
        if !akort_proto::is_repo_root_path(parent) {
            return Err(invalid());
        }
        if is_agent_scratch_workspace(parent) {
            tracing::warn!(
                raw,
                main_root = parent,
                "rejecting direct import whose main repository is an agent scratch directory"
            );
            return Err(invalid().with_reason(SCRATCH_WORKSPACE_REJECTED));
        }
        let parent = parent.to_owned();
        return Ok((path, Some(parent)));
    }
    Ok((path, None))
}

#[cfg(unix)]
fn fingerprint_resolved_repo(dest: &str) -> Result<Fingerprint, Rejection> {
    let dest_path = Path::new(dest);
    let checked = fs::symlink_metadata(dest_path).map_err(|_| invalid())?;
    let (source, stat) = open_source(SourceKind::Repo, dest_path)?;
    if stat_identity(&stat) != (checked.dev(), checked.ino()) {
        return Err(invalid());
    }
    let digest = root_digest(SourceKind::Repo, &source)?;
    Ok(fingerprint(&stat, digest))
}

#[cfg(unix)]
#[doc(hidden)]
pub fn scan(kind: SourceKind, raw: &str, state_dir: &Path) -> Result<Scan, Rejection> {
    if kind.is_snapshot() {
        return super::snapshots::scan(kind, raw, state_dir);
    }
    let (path, resolved_workspace_root) = contained_source(kind, raw, state_dir)?;
    let checked = fs::symlink_metadata(&path).map_err(|_| invalid())?;
    #[cfg(any(test, feature = "test-support"))]
    hooks::before_open();
    let (source, stat) = open_source(kind, &path)?;
    if stat_identity(&stat) != (checked.dev(), checked.ino()) {
        return Err(invalid());
    }
    let (digest, turns) = match kind {
        SourceKind::Repo | SourceKind::Dir => (root_digest(kind, &source)?, Vec::new()),
        _ => read_session(source, stat.st_size as u64)?,
    };
    let resolved_fingerprint = match (kind, resolved_workspace_root.as_deref()) {
        (SourceKind::Repo | SourceKind::Dir, Some(dest)) => Some(fingerprint_resolved_repo(dest)?),
        _ => None,
    };
    Ok(Scan {
        path: path.to_str().ok_or_else(invalid)?.to_owned(),
        resolved_workspace_root,
        resolved_fingerprint,
        fingerprint: fingerprint(&stat, digest),
        turns,
        items: Vec::new(),
        migration: None,
    })
}

/// O(1) writer re-check of the fingerprinted root identity; snapshots defer to their live-safe root check.
#[cfg(unix)]
pub(super) fn unchanged(kind: SourceKind, path: &str, expected: &Fingerprint) -> bool {
    if kind.is_snapshot() {
        return super::snapshots::unchanged(kind, Path::new(path), expected);
    }
    let Ok((source, stat)) = open_source(kind, Path::new(path)) else {
        return false;
    };
    let digest = match kind {
        SourceKind::Repo | SourceKind::Dir => root_digest(kind, &source),
        _ => Ok(expected.digest.clone()),
    };
    digest.is_ok_and(|digest| expected.same_source(kind, &fingerprint(&stat, digest)))
}

/// Opens the source without following a symlink in any component; a repo/dir must be a directory, a session a file.
#[cfg(unix)]
fn open_source(kind: SourceKind, path: &Path) -> Result<(OwnedFd, Stat), Rejection> {
    let fd = match kind {
        SourceKind::Repo | SourceKind::Dir => {
            crate::docs::open_root(path).map_err(|_| invalid())?
        }
        _ => {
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
        SourceKind::Repo | SourceKind::Dir => FileType::Directory,
        _ => FileType::RegularFile,
    };
    if FileType::from_raw_mode(stat.st_mode) != expected {
        return Err(invalid());
    }
    Ok((fd, stat))
}

/// `(st_dev, st_ino)` as `u64`; macOS declares `st_dev` as `i32`, so the cast is a no-op only on some targets.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn stat_identity(stat: &Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn fingerprint(stat: &Stat, digest: String) -> Fingerprint {
    let (dev, ino) = stat_identity(stat);
    Fingerprint {
        dev,
        ino,
        mtime_ns: stat.st_mtime * 1_000_000_000 + stat.st_mtime_nsec as i64,
        size: stat.st_size as u64,
        digest,
    }
}

/// Identity of a repo's `.git` entry, read through the opened root and never followed; a plain dir has none.
#[cfg(unix)]
fn root_digest(kind: SourceKind, root: &OwnedFd) -> Result<String, Rejection> {
    if kind != SourceKind::Repo {
        return Ok(String::new());
    }
    let stat =
        rustix::fs::statat(root, c".git", AtFlags::SYMLINK_NOFOLLOW).map_err(|_| invalid())?;
    let tag = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => 'd',
        FileType::RegularFile => 'f',
        _ => return Err(invalid()),
    };
    Ok(git_digest(tag, stat_identity(&stat)))
}

fn git_digest(tag: char, (dev, ino): (u64, u64)) -> String {
    format!("git:{tag}:{dev}:{ino}")
}

#[cfg(not(unix))]
fn fingerprint_resolved_repo(dest: &str) -> Result<Fingerprint, Rejection> {
    let dest_path = Path::new(dest);
    #[cfg(windows)]
    let (_file, metadata, (dev, ino)) = open_source_windows(SourceKind::Repo, dest_path)?;
    #[cfg(not(windows))]
    let (metadata, (dev, ino)) = (source_metadata(SourceKind::Repo, dest_path)?, (0u64, 0u64));
    let digest = root_digest(SourceKind::Repo, dest_path)?;
    Ok(portable_fingerprint(&metadata, dev, ino, digest))
}

/// Portable scan without fd anchoring: links and reparse points are refused outright on open.
#[cfg(not(unix))]
#[doc(hidden)]
pub fn scan(kind: SourceKind, raw: &str, state_dir: &Path) -> Result<Scan, Rejection> {
    if kind.is_snapshot() {
        return super::snapshots::scan(kind, raw, state_dir);
    }
    let (path, resolved_workspace_root) = contained_source(kind, raw, state_dir)?;
    #[cfg(any(test, feature = "test-support"))]
    hooks::before_open();
    #[cfg(windows)]
    let (file, metadata, (dev, ino)) = open_source_windows(kind, &path)?;
    #[cfg(not(windows))]
    let (metadata, (dev, ino)) = (source_metadata(kind, &path)?, (0u64, 0u64));
    let (digest, turns) = match kind {
        SourceKind::Repo | SourceKind::Dir => (root_digest(kind, &path)?, Vec::new()),
        _ => {
            #[cfg(not(windows))]
            let file = fs::File::open(&path).map_err(|_| invalid())?;
            read_session_file(file, metadata.len())?
        }
    };
    let resolved_fingerprint = match (kind, resolved_workspace_root.as_deref()) {
        (SourceKind::Repo | SourceKind::Dir, Some(dest)) => Some(fingerprint_resolved_repo(dest)?),
        _ => None,
    };
    Ok(Scan {
        path: path.to_str().ok_or_else(invalid)?.to_owned(),
        resolved_workspace_root,
        resolved_fingerprint,
        fingerprint: portable_fingerprint(&metadata, dev, ino, digest),
        turns,
        items: Vec::new(),
        migration: None,
    })
}

#[cfg(not(unix))]
pub(super) fn unchanged(kind: SourceKind, path: &str, expected: &Fingerprint) -> bool {
    if kind.is_snapshot() {
        return super::snapshots::unchanged(kind, Path::new(path), expected);
    }
    let path = Path::new(path);
    #[cfg(windows)]
    let opened = open_source_windows(kind, path).map(|(_, meta, identity)| (meta, identity));
    #[cfg(not(windows))]
    let opened = source_metadata(kind, path).map(|meta| (meta, (0u64, 0u64)));
    let Ok((meta, (dev, ino))) = opened else {
        return false;
    };
    let digest = match kind {
        SourceKind::Repo | SourceKind::Dir => root_digest(kind, path),
        _ => Ok(expected.digest.clone()),
    };
    digest.is_ok_and(|digest| {
        expected.same_source(kind, &portable_fingerprint(&meta, dev, ino, digest))
    })
}

#[cfg(windows)]
fn open_source_windows(
    kind: SourceKind,
    path: &Path,
) -> Result<(fs::File, fs::Metadata, (u64, u64)), Rejection> {
    let file = match kind {
        SourceKind::Repo | SourceKind::Dir => open_entry_no_reparse(path),
        _ => open_no_reparse(path),
    }
    .map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    let matches = match kind {
        SourceKind::Repo | SourceKind::Dir => metadata.is_dir(),
        _ => metadata.is_file(),
    };
    if is_link(&metadata) || !matches {
        return Err(invalid());
    }
    let identity = file_identity(&file).ok_or_else(invalid)?;
    Ok((file, metadata, identity))
}

/// Opens a file, directory or link itself for metadata only, never traversing a final reparse point.
#[cfg(windows)]
fn open_entry_no_reparse(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Opens a file for reading without traversing a final reparse point (symlink or junction).
#[cfg(windows)]
pub(super) fn open_no_reparse(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// `(volume serial, file index)`: the Windows equivalent of `(st_dev, st_ino)`.
#[cfg(windows)]
pub(super) fn file_identity(file: &fs::File) -> Option<(u64, u64)> {
    let info = winapi_util::file::information(file).ok()?;
    Some((info.volume_serial_number(), info.file_index()))
}

#[cfg(all(not(unix), not(windows)))]
fn source_metadata(kind: SourceKind, path: &Path) -> Result<fs::Metadata, Rejection> {
    let metadata = fs::symlink_metadata(path).map_err(|_| invalid())?;
    let matches = match kind {
        SourceKind::Repo | SourceKind::Dir => metadata.is_dir(),
        _ => metadata.is_file(),
    };
    if is_link(&metadata) || !matches {
        return Err(invalid());
    }
    Ok(metadata)
}

#[cfg(not(unix))]
pub(super) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

#[cfg(not(unix))]
fn portable_fingerprint(
    metadata: &fs::Metadata,
    dev: u64,
    ino: u64,
    digest: String,
) -> Fingerprint {
    let mtime_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(0);
    Fingerprint {
        dev,
        ino,
        mtime_ns,
        size: metadata.len(),
        digest,
    }
}

/// Identity of a repo's `.git` entry, never followed through a link or reparse point; a plain dir has none.
#[cfg(not(unix))]
fn root_digest(kind: SourceKind, root: &Path) -> Result<String, Rejection> {
    if kind != SourceKind::Repo {
        return Ok(String::new());
    }
    let git = root.join(".git");
    #[cfg(windows)]
    let (metadata, identity) = {
        let file = open_entry_no_reparse(&git).map_err(|_| invalid())?;
        let metadata = file.metadata().map_err(|_| invalid())?;
        (metadata, file_identity(&file).ok_or_else(invalid)?)
    };
    #[cfg(not(windows))]
    let (metadata, identity) = (
        fs::symlink_metadata(&git).map_err(|_| invalid())?,
        (0u64, 0u64),
    );
    if is_link(&metadata) {
        return Err(invalid());
    }
    let tag = if metadata.is_dir() {
        'd'
    } else if metadata.is_file() {
        'f'
    } else {
        return Err(invalid());
    };
    Ok(git_digest(tag, identity))
}

#[cfg(unix)]
fn read_session(source: OwnedFd, len: u64) -> Result<(String, Vec<SessionTurn>), Rejection> {
    read_session_file(fs::File::from(source), len)
}

fn read_session_file(file: fs::File, len: u64) -> Result<(String, Vec<SessionTurn>), Rejection> {
    if len > MAX_SESSION_BYTES {
        return Err(issue(IssueCode::SliceTooLarge));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SESSION_BYTES + 1)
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
        let Some(turn) = session_turn(assistant, &content_text(message.get("content"))) else {
            continue;
        };
        if turns.len() == MAX_SESSION_TURNS {
            return Err(issue(IssueCode::SliceTooLarge));
        }
        turns.push(turn);
    }
    if turns.is_empty() {
        return Err(invalid());
    }
    Ok(turns)
}

/// A scrubbed, clipped transcript turn, or `None` for blank text.
pub(super) fn session_turn(assistant: bool, text: &str) -> Option<SessionTurn> {
    if text.trim().is_empty() {
        return None;
    }
    let scrubbed = scrub_session_text(text);
    Some(SessionTurn {
        assistant,
        text: clip(scrubbed.text, MAX_TURN_BYTES),
        scrubbed: scrubbed.fully_scrubbed,
    })
}

pub(super) fn content_text(content: Option<&serde_json::Value>) -> String {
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

pub(super) fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

const REDACTED: &str = "[redacted]";
const MIN_SECRET_LEN: usize = 8;
const TOKEN_PREFIXES: [&str; 11] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
    "AKIA",
    "tok_",
];

/// Result of scrubbing imported session text; `fully_scrubbed` is `false` whenever truncated or
/// malformed sensitive structures prevent proving complete redaction.
pub(crate) struct ScrubOutcome {
    pub text: String,
    pub fully_scrubbed: bool,
}

/// Scrubs credentials, sensitive assignments, structured password/token fields, bearer tokens,
/// private keys, and URL userinfo from imported session text.
pub(crate) fn scrub_session_text(text: &str) -> ScrubOutcome {
    let (without_pem, pem_complete) = scrub_pem_private_keys(text);
    let without_bearers = akort_daemon_kernel::redact::redact_bearers(&without_pem);
    let without_userinfo = scrub_url_userinfo(&without_bearers);
    let structured = scrub_structured_credentials(&without_userinfo);
    let final_text = scrub_credential_shapes(&structured.text);
    ScrubOutcome {
        text: final_text,
        fully_scrubbed: pem_complete && structured.fully_scrubbed,
    }
}

fn scrub_pem_private_keys(text: &str) -> (String, bool) {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const PRIVATE_KEY_MARKER: &str = "PRIVATE KEY-----";
    const END_PREFIX: &str = "-----END ";

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(begin) = rest.find(BEGIN_PREFIX) {
        let after_begin = &rest[begin..];
        let Some(header_end_rel) = after_begin.find('\n').or(Some(after_begin.len())) else {
            break;
        };
        let header = &after_begin[..header_end_rel];
        if !header.contains(PRIVATE_KEY_MARKER) {
            let advance = begin + BEGIN_PREFIX.len();
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
            continue;
        }
        out.push_str(&rest[..begin]);
        out.push_str(REDACTED);
        let body = &after_begin[header_end_rel..];
        if let Some(end_pos) = body.find(END_PREFIX) {
            let tail = &body[end_pos..];
            if let Some(marker_pos) = tail.find(PRIVATE_KEY_MARKER) {
                rest = &tail[marker_pos + PRIVATE_KEY_MARKER.len()..];
                continue;
            }
        }
        // Truncated PEM private key block without a closing footer: redact through EOF and fail closed.
        return (out, false);
    }
    out.push_str(rest);
    (out, true)
}

fn scrub_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let auth_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')'))
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push_str(&authority[at..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[auth_end..];
    }
    out.push_str(rest);
    out
}

const SENSITIVE_FIELD_SUBSTRINGS: [&str; 12] = [
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "API-KEY",
    "APIKEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
    "AUTH_KEY",
    "SESSION_ID",
];

const SENSITIVE_EXACT_NAMES: [&str; 7] = [
    "PASS",
    "PWD",
    "AUTHORIZATION",
    "PROXY-AUTHORIZATION",
    "COOKIE",
    "SET-COOKIE",
    "X-API-KEY",
];

pub(super) fn is_sensitive_key_name(name: &str) -> bool {
    let trimmed = name.trim_start_matches('-');
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    SENSITIVE_EXACT_NAMES.contains(&upper.as_str())
        || SENSITIVE_FIELD_SUBSTRINGS
            .iter()
            .any(|part| upper.contains(part))
        || upper.ends_with("_KEY")
        || upper.ends_with("-KEY")
        || upper.ends_with("_PASS")
        || upper.ends_with("-PASS")
        || upper.ends_with("_AUTH")
        || upper.ends_with("-AUTH")
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Scans the end of a quoted value starting at the opening quote `quote` at `bytes[start]`.
/// Returns the byte index immediately AFTER the closing quote (or `bytes.len()` if unterminated).
fn scan_quoted_value(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// Scans an unquoted assignment/field value until whitespace or structural delimiter.
fn scan_unquoted_value(bytes: &[u8], start: usize, stop_at_space: bool) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(
            b,
            b'\n' | b'\r' | b'&' | b';' | b',' | b')' | b']' | b'}' | b'"' | b'\''
        ) || (stop_at_space && b.is_ascii_whitespace())
        {
            break;
        }
        i += 1;
    }
    i
}

const fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// Byte offset of the first `\r` or `\n` at or after `pos`, or `bytes.len()`.
fn line_end_from(bytes: &[u8], pos: usize) -> usize {
    bytes[pos..]
        .iter()
        .position(|b| matches!(b, b'\r' | b'\n'))
        .map_or(bytes.len(), |off| pos + off)
}

/// Leading horizontal indent (`' '` / `'\t'`) of the line containing byte offset `pos`.
fn line_indent_at(bytes: &[u8], pos: usize) -> usize {
    let line_start = bytes[..pos]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |nl| nl + 1);
    bytes[line_start..pos]
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t'))
        .count()
}

/// True when the next non-blank, non-comment line starting at/after `after_nl` is strictly more
/// indented than `key_indent` (i.e. an indented YAML block/nested value under a sensitive key).
fn has_indented_yaml_child(bytes: &[u8], after_nl: usize, key_indent: usize) -> bool {
    let mut pos = after_nl;
    while pos < bytes.len() {
        while pos < bytes.len() && matches!(bytes[pos], b'\r' | b'\n') {
            pos += 1;
        }
        if pos >= bytes.len() {
            return false;
        }
        let indent_start = pos;
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            return false;
        }
        if matches!(bytes[pos], b'\r' | b'\n') {
            continue;
        }
        if bytes[pos] == b'#' {
            pos = line_end_from(bytes, pos);
            continue;
        }
        return (pos - indent_start) > key_indent;
    }
    false
}

/// Scans an unquoted YAML plain scalar on the current line, stopping only before `\r`/`\n`
/// or a YAML inline comment (`<ws>#`), and trimming trailing horizontal whitespace so inline
/// comments and line endings remain intact.
fn scan_yaml_plain_value(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
        if bytes[i] == b'#' && i > start && matches!(bytes[i - 1], b' ' | b'\t') {
            break;
        }
        i += 1;
    }
    while i > start && matches!(bytes[i - 1], b' ' | b'\t') {
        i -= 1;
    }
    i
}

/// True when `bytes[pos..]` starts an unquoted YAML mapping key (`ident <ws> :`).
fn starts_unquoted_mapping_key(bytes: &[u8], pos: usize) -> bool {
    if pos >= bytes.len() || !is_ident_byte(bytes[pos]) {
        return false;
    }
    let mut k = pos;
    while k < bytes.len() && is_ident_byte(bytes[k]) {
        k += 1;
    }
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
        k += 1;
    }
    k < bytes.len() && bytes[k] == b':'
}

/// Recursively scrubs a parsed RFC 8259 JSON value. Sensitive object keys have any non-null,
/// non-bool, non-empty value replaced with `"[redacted]"`; non-sensitive string values are
/// scrubbed through `scrub_session_text` so embedded credentials cannot hide inside JSON strings.
fn scrub_json_value(val: &mut serde_json::Value) -> bool {
    match val {
        serde_json::Value::Object(map) => {
            let mut ok = true;
            for (k, v) in map.iter_mut() {
                if is_sensitive_key_name(k) {
                    match v {
                        serde_json::Value::Null | serde_json::Value::Bool(_) => {}
                        serde_json::Value::String(s) => {
                            if !s.is_empty() && s != REDACTED {
                                *s = REDACTED.to_owned();
                            }
                        }
                        serde_json::Value::Number(_) => {
                            *v = serde_json::Value::String(REDACTED.to_owned());
                        }
                        serde_json::Value::Array(arr) => {
                            if !arr.is_empty() {
                                *v = serde_json::Value::String(REDACTED.to_owned());
                            }
                        }
                        serde_json::Value::Object(obj) => {
                            if !obj.is_empty() {
                                *v = serde_json::Value::String(REDACTED.to_owned());
                            }
                        }
                    }
                } else {
                    ok &= scrub_json_value(v);
                }
            }
            ok
        }
        serde_json::Value::Array(arr) => {
            let mut ok = true;
            for item in arr.iter_mut() {
                ok &= scrub_json_value(item);
            }
            ok
        }
        serde_json::Value::String(s) => {
            if !s.is_empty() && s != REDACTED {
                let scrubbed = scrub_session_text(s);
                *s = scrubbed.text;
                scrubbed.fully_scrubbed
            } else {
                true
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => true,
    }
}

/// True when `text[val_start..]` is the complete `[redacted]` marker (terminated strictly by EOF,
/// newline, or horizontal whitespace + `# comment`), with no deeper-indented YAML continuation
/// line beneath it.
fn is_complete_redacted_value(
    text: &str,
    bytes: &[u8],
    val_start: usize,
    key_indent: usize,
) -> bool {
    if !text[val_start..].starts_with(REDACTED) {
        return false;
    }
    let after = val_start + REDACTED.len();
    if after == bytes.len() {
        return true;
    }
    if !matches!(bytes[after], b' ' | b'\t' | b'\r' | b'\n') {
        return false;
    }
    let mut k = after;
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
        k += 1;
    }
    if k == bytes.len() {
        return true;
    }
    let eol = if bytes[k] == b'#' {
        line_end_from(bytes, k)
    } else if matches!(bytes[k], b'\r' | b'\n') {
        k
    } else {
        return false;
    };
    eol == bytes.len() || !has_indented_yaml_child(bytes, eol, key_indent)
}

/// Emits a redacted quoted value starting at `val_start` (whose byte is `quote`); returns
/// `(next_index, terminated)`. Unterminated quoted values are redacted through EOF and report
/// `terminated = false` so callers fail closed on scrub completeness.
fn redact_quoted_value(
    text: &str,
    bytes: &[u8],
    val_start: usize,
    out: &mut String,
) -> (usize, bool) {
    let vq = bytes[val_start];
    let val_end = scan_quoted_value(bytes, val_start, vq);
    let terminated = val_end > val_start + 1 && bytes[val_end - 1] == vq;
    if !terminated {
        out.push(vq as char);
        out.push_str(REDACTED);
        return (val_end, false);
    }
    let inner = &text[val_start + 1..val_end - 1];
    if inner.is_empty() {
        out.push_str(&text[val_start..val_end]);
    } else {
        out.push(vq as char);
        out.push_str(REDACTED);
        out.push(vq as char);
    }
    (val_end, true)
}

/// Redacts `KEY=value`, `--flag value`, RFC 8259 JSON objects (parsed via `serde_json`), YAML
/// `key: value` / `"key": value`, and sensitive HTTP headers (`Authorization:`, `X-Api-Key:`,
/// `Cookie:`) for sensitive key names. Sets `fully_scrubbed = false` if a sensitive field's value
/// is truncated, block-scalar, or malformed.
fn scrub_structured_credentials(text: &str) -> ScrubOutcome {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut fully_scrubbed = true;
    let mut at_line_indent = true;
    let mut line_starts_with_hash = false;
    let mut saw_unparsed_json_open = false;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\n' {
            at_line_indent = true;
            line_starts_with_hash = false;
        } else if at_line_indent && !matches!(bytes[i], b' ' | b'\t' | b'\r') {
            line_starts_with_hash = bytes[i] == b'#';
            at_line_indent = false;
        }

        // 0. Valid RFC 8259 JSON object: always attempt `serde_json` at every `{` so inline JSON
        //    after `#` (e.g. `note #1 {"\u0070assword": "..."}`) parses cleanly. Only mark
        //    `saw_unparsed_json_open` on parse failure when the line does not start with `#` (so
        //    `# {\n"password": ...` stays clean YAML while malformed JSON fails closed).
        if bytes[i] == b'{' {
            let mut stream =
                serde_json::Deserializer::from_str(&text[i..]).into_iter::<serde_json::Value>();
            if let Some(Ok(mut val)) = stream.next() {
                let end = i + stream.byte_offset();
                if val.is_object() && end > i {
                    if !scrub_json_value(&mut val) {
                        fully_scrubbed = false;
                    }
                    if let Ok(serialized) = serde_json::to_string(&val) {
                        out.push_str(&serialized);
                        i = end;
                        at_line_indent = false;
                        line_starts_with_hash = false;
                        continue;
                    }
                    fully_scrubbed = false;
                }
            }
            if !line_starts_with_hash {
                saw_unparsed_json_open = true;
            }
        }

        // 1. Quoted key outside a valid JSON object (YAML / partial JSON): pure YAML/text rules.
        if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            let key_end_with_quote = scan_quoted_value(bytes, i, quote);
            if key_end_with_quote > i + 2 && bytes[key_end_with_quote - 1] == quote {
                let raw_key = &text[i + 1..key_end_with_quote - 1];
                let mut j = key_end_with_quote;
                while j < bytes.len() && is_json_ws(bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    let decoded_key = if quote == b'"' && raw_key.contains('\\') {
                        match serde_json::from_str::<String>(&text[i..key_end_with_quote]) {
                            Ok(decoded) => Some(decoded),
                            Err(_) => {
                                fully_scrubbed = false;
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let key_is_sensitive = match decoded_key.as_deref() {
                        Some(decoded) => is_sensitive_key_name(decoded),
                        None => is_sensitive_key_name(raw_key),
                    };
                    if key_is_sensitive {
                        if saw_unparsed_json_open {
                            fully_scrubbed = false;
                        }
                        let key_indent = line_indent_at(bytes, i);
                        let mut same_line_start = j + 1;
                        while same_line_start < bytes.len()
                            && matches!(bytes[same_line_start], b' ' | b'\t')
                        {
                            same_line_start += 1;
                        }

                        // YAML inline `# comment` on an empty quoted key (`"api_key": # comment`).
                        if same_line_start < bytes.len()
                            && same_line_start > j + 1
                            && bytes[same_line_start] == b'#'
                        {
                            let eol = line_end_from(bytes, same_line_start);
                            if eol < bytes.len() && has_indented_yaml_child(bytes, eol, key_indent)
                            {
                                fully_scrubbed = false;
                            }
                            out.push_str(&text[i..=j]);
                            i = j + 1;
                            continue;
                        }

                        let crossed_newline = same_line_start < bytes.len()
                            && matches!(bytes[same_line_start], b'\r' | b'\n');
                        let mut val_start = same_line_start;
                        while val_start < bytes.len() && is_json_ws(bytes[val_start]) {
                            val_start += 1;
                        }
                        if val_start >= bytes.len() {
                            fully_scrubbed = false;
                            out.push_str(&text[i..]);
                            break;
                        }

                        if is_complete_redacted_value(text, bytes, val_start, key_indent) {
                            out.push_str(&text[i..val_start + REDACTED.len()]);
                            i = val_start + REDACTED.len();
                            continue;
                        }

                        if matches!(bytes[val_start], b'"' | b'\'') {
                            // Across a newline, distinguish multiline quoted values from a
                            // sibling/nested YAML quoted key (`"key":\n"other": "val"`).
                            if crossed_newline {
                                let q_end = scan_quoted_value(bytes, val_start, bytes[val_start]);
                                let mut after_q = q_end;
                                while after_q < bytes.len()
                                    && matches!(bytes[after_q], b' ' | b'\t')
                                {
                                    after_q += 1;
                                }
                                let is_quoted_key = q_end > val_start + 1
                                    && bytes[q_end - 1] == bytes[val_start]
                                    && after_q < bytes.len()
                                    && bytes[after_q] == b':';
                                if is_quoted_key {
                                    if has_indented_yaml_child(bytes, same_line_start, key_indent) {
                                        fully_scrubbed = false;
                                    }
                                    out.push_str(&text[i..=j]);
                                    i = j + 1;
                                    continue;
                                }
                            }
                            out.push_str(&text[i..val_start]);
                            let (val_end, terminated) =
                                redact_quoted_value(text, bytes, val_start, &mut out);
                            if !terminated {
                                fully_scrubbed = false;
                            }
                            i = val_end;
                            continue;
                        } else if matches!(bytes[val_start], b'|' | b'>') {
                            // YAML block scalar indicator (`|` / `>`) under a quoted key: fail closed
                            // without replacing the indicator so indented secret lines stay private.
                            fully_scrubbed = false;
                            out.push_str(&text[i..=j]);
                            i = j + 1;
                            continue;
                        } else if matches!(bytes[val_start], b'{' | b'[') {
                            // Composite value under a sensitive key: advance past `{`/`[` so nested
                            // keys still scrub, but mark unverified unless closed empty `{}`/`[]`.
                            let mut k = val_start + 1;
                            while k < bytes.len() && is_json_ws(bytes[k]) {
                                k += 1;
                            }
                            let closing = if bytes[val_start] == b'{' { b'}' } else { b']' };
                            if !(k < bytes.len() && bytes[k] == closing) {
                                fully_scrubbed = false;
                            }
                            out.push_str(&text[i..=val_start]);
                            i = val_start + 1;
                            continue;
                        } else {
                            // Pure YAML/text fallback: never split plain scalars at JSON punctuation;
                            // scan through end-of-line (stopping only before `<ws>#`).
                            if crossed_newline {
                                if bytes[val_start] == b'#'
                                    || starts_unquoted_mapping_key(bytes, val_start)
                                {
                                    if has_indented_yaml_child(bytes, same_line_start, key_indent) {
                                        fully_scrubbed = false;
                                    }
                                    out.push_str(&text[i..=j]);
                                    i = j + 1;
                                    continue;
                                }
                                if bytes[val_start] == b'-'
                                    && (val_start + 1 == bytes.len()
                                        || matches!(
                                            bytes[val_start + 1],
                                            b' ' | b'\t' | b'\r' | b'\n'
                                        ))
                                {
                                    fully_scrubbed = false;
                                    out.push_str(&text[i..=j]);
                                    i = j + 1;
                                    continue;
                                }
                            }
                            let yaml_end = scan_yaml_plain_value(bytes, val_start);
                            let raw_val = &text[val_start..yaml_end];
                            if raw_val.is_empty() {
                                fully_scrubbed = false;
                                out.push_str(&text[i..val_start]);
                                i = val_start;
                                continue;
                            }
                            let eol = line_end_from(bytes, yaml_end);
                            if eol < bytes.len() && has_indented_yaml_child(bytes, eol, key_indent)
                            {
                                fully_scrubbed = false;
                            }
                            if matches!(raw_val, "null" | "true" | "false") {
                                out.push_str(&text[i..yaml_end]);
                            } else {
                                out.push_str(&text[i..val_start]);
                                out.push_str(REDACTED);
                            }
                            i = yaml_end;
                            continue;
                        }
                    }
                }
            }
            out.push(quote as char);
            i += 1;
            continue;
        }

        // 2. Unquoted identifier / CLI flag (`KEY=val`, `key: val`, `--password val`)
        let at_word_boundary = i == 0 || !is_ident_byte(bytes[i - 1]);
        if at_word_boundary && is_ident_byte(bytes[i]) {
            let mut key_end = i;
            while key_end < bytes.len() && is_ident_byte(bytes[key_end]) {
                key_end += 1;
            }
            let key = &text[i..key_end];
            if is_sensitive_key_name(key) && key_end < bytes.len() {
                if saw_unparsed_json_open
                    && (matches!(bytes[key_end], b'=' | b':')
                        || (key.starts_with("--") && matches!(bytes[key_end], b' ' | b'\t')))
                {
                    fully_scrubbed = false;
                }
                // 2a. `KEY=value` or `--api-key=value`
                if bytes[key_end] == b'=' {
                    let val_start = key_end + 1;
                    if val_start < bytes.len() && matches!(bytes[val_start], b'"' | b'\'') {
                        out.push_str(&text[i..val_start]);
                        let (val_end, terminated) =
                            redact_quoted_value(text, bytes, val_start, &mut out);
                        if !terminated {
                            fully_scrubbed = false;
                        }
                        i = val_end;
                        continue;
                    } else if val_start < bytes.len() && !bytes[val_start].is_ascii_whitespace() {
                        if text[val_start..].starts_with(REDACTED) {
                            let after = val_start + REDACTED.len();
                            if after == bytes.len()
                                || bytes[after].is_ascii_whitespace()
                                || matches!(bytes[after], b';' | b'&' | b')' | b',')
                            {
                                out.push_str(&text[i..after]);
                                i = after;
                                continue;
                            }
                        }
                        let val_end = scan_unquoted_value(bytes, val_start, true);
                        if val_end > val_start {
                            out.push_str(&text[i..val_start]);
                            out.push_str(REDACTED);
                            i = val_end;
                            continue;
                        }
                    }
                }

                // 2b. Unquoted YAML `password: value` or HTTP header `X-Api-Key: value`.
                // Never cross a newline onto a sibling key: only consume same-line values; if a
                // newline leads to an indented child block under a sensitive key, fail closed.
                if bytes[key_end] == b':' {
                    let key_indent = line_indent_at(bytes, i);
                    let mut val_start = key_end + 1;
                    while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                        val_start += 1;
                    }
                    if val_start >= bytes.len() || matches!(bytes[val_start], b'\n' | b'\r') {
                        if val_start < bytes.len()
                            && has_indented_yaml_child(bytes, val_start, key_indent)
                        {
                            fully_scrubbed = false;
                        }
                        out.push_str(&text[i..=key_end]);
                        i = key_end + 1;
                        continue;
                    }
                    if val_start > key_end + 1 {
                        if bytes[val_start] == b'#' {
                            // YAML inline comment on an empty key (`api_key: # comment`).
                            let eol = line_end_from(bytes, val_start);
                            if eol < bytes.len() && has_indented_yaml_child(bytes, eol, key_indent)
                            {
                                fully_scrubbed = false;
                            }
                            out.push_str(&text[i..=key_end]);
                            i = key_end + 1;
                            continue;
                        }
                        if is_complete_redacted_value(text, bytes, val_start, key_indent) {
                            out.push_str(&text[i..val_start + REDACTED.len()]);
                            i = val_start + REDACTED.len();
                            continue;
                        }
                        if matches!(bytes[val_start], b'"' | b'\'') {
                            out.push_str(&text[i..val_start]);
                            let (val_end, terminated) =
                                redact_quoted_value(text, bytes, val_start, &mut out);
                            if !terminated {
                                fully_scrubbed = false;
                            }
                            i = val_end;
                            continue;
                        } else if matches!(bytes[val_start], b'|' | b'>') {
                            // YAML block scalar indicator (`|` / `>`): fail closed so multiline
                            // block secrets stay private.
                            fully_scrubbed = false;
                            out.push_str(&text[i..=key_end]);
                            i = key_end + 1;
                            continue;
                        } else if matches!(bytes[val_start], b'{' | b'[') {
                            let mut k = val_start + 1;
                            while k < bytes.len() && is_json_ws(bytes[k]) {
                                k += 1;
                            }
                            let closing = if bytes[val_start] == b'{' { b'}' } else { b']' };
                            if !(k < bytes.len() && bytes[k] == closing) {
                                fully_scrubbed = false;
                            }
                            out.push_str(&text[i..=val_start]);
                            i = val_start + 1;
                            continue;
                        } else {
                            let header_line = matches!(
                                key.to_ascii_uppercase().as_str(),
                                "AUTHORIZATION" | "PROXY-AUTHORIZATION" | "COOKIE" | "SET-COOKIE"
                            );
                            let val_end = if header_line {
                                line_end_from(bytes, val_start)
                            } else {
                                scan_yaml_plain_value(bytes, val_start)
                            };
                            let raw_val = text[val_start..val_end].trim();
                            let eol = line_end_from(bytes, val_end);
                            if eol < bytes.len() && has_indented_yaml_child(bytes, eol, key_indent)
                            {
                                fully_scrubbed = false;
                            }
                            if !raw_val.is_empty() {
                                if matches!(raw_val, "null" | "true" | "false") {
                                    out.push_str(&text[i..val_end]);
                                } else {
                                    out.push_str(&text[i..val_start]);
                                    out.push_str(REDACTED);
                                }
                                i = val_end;
                                continue;
                            }
                        }
                    }
                }

                // 2c. CLI flag with space-separated value: `--password secret`, `--api-key secret`
                if key.starts_with("--")
                    && key_end < bytes.len()
                    && matches!(bytes[key_end], b' ' | b'\t')
                {
                    let mut val_start = key_end;
                    while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                        val_start += 1;
                    }
                    if val_start < bytes.len() && matches!(bytes[val_start], b'"' | b'\'') {
                        out.push_str(&text[i..val_start]);
                        let (val_end, terminated) =
                            redact_quoted_value(text, bytes, val_start, &mut out);
                        if !terminated {
                            fully_scrubbed = false;
                        }
                        i = val_end;
                        continue;
                    } else if val_start < bytes.len()
                        && bytes[val_start] != b'-'
                        && !bytes[val_start].is_ascii_whitespace()
                    {
                        if text[val_start..].starts_with(REDACTED) {
                            let after = val_start + REDACTED.len();
                            if after == bytes.len()
                                || bytes[after].is_ascii_whitespace()
                                || matches!(bytes[after], b';' | b'&' | b')' | b',')
                            {
                                out.push_str(&text[i..after]);
                                i = after;
                                continue;
                            }
                        }
                        let val_end = scan_unquoted_value(bytes, val_start, true);
                        if val_end > val_start {
                            out.push_str(&text[i..val_start]);
                            out.push_str(REDACTED);
                            i = val_end;
                            continue;
                        }
                    }
                }
            }
            out.push_str(key);
            i = key_end;
            continue;
        }

        let ch = text[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    ScrubOutcome {
        text: out,
        fully_scrubbed,
    }
}

/// Excludes `=` so `KEY=sk-...` splits at `=` and still matches recognized token prefixes.
const fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/')
}

fn looks_secret(token: &str) -> bool {
    if token.len() < MIN_SECRET_LEN {
        return false;
    }
    TOKEN_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
        || (token.starts_with("eyJ") && token.matches('.').count() >= 2)
}

fn scrub_credential_shapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    let mut after_auth_scheme = false;
    let mut eat_base64_padding = false;
    let flush = |token: &mut String,
                 out: &mut String,
                 after_auth_scheme: &mut bool,
                 eat_base64_padding: &mut bool| {
        if token.is_empty() {
            return;
        }
        if *after_auth_scheme || looks_secret(token) {
            out.push_str(REDACTED);
            *eat_base64_padding = *after_auth_scheme;
            *after_auth_scheme = false;
        } else {
            *after_auth_scheme =
                token.eq_ignore_ascii_case("bearer") || token.eq_ignore_ascii_case("basic");
            *eat_base64_padding = false;
            out.push_str(token);
        }
        token.clear();
    };
    for c in text.chars() {
        if is_token_char(c) {
            eat_base64_padding = false;
            token.push(c);
        } else {
            flush(
                &mut token,
                &mut out,
                &mut after_auth_scheme,
                &mut eat_base64_padding,
            );
            if eat_base64_padding && c == '=' {
                continue;
            }
            eat_base64_padding = false;
            if !c.is_whitespace() {
                after_auth_scheme = false;
            }
            out.push(c);
        }
    }
    flush(
        &mut token,
        &mut out,
        &mut after_auth_scheme,
        &mut eat_base64_padding,
    );
    out
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod hooks {
    use std::cell::RefCell;
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::sync::Mutex;

    static SCANNED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    #[cfg(unix)]
    static OPENED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    /// Every path a snapshot scan opened (file, directory or database), so tests can prove what it never opened.
    pub(crate) fn record_opened_path(path: &Path) {
        #[cfg(unix)]
        OPENED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(path.to_path_buf());
        #[cfg(not(unix))]
        let _ = path;
    }

    #[cfg(all(test, unix))]
    pub(crate) fn opened_paths() -> Vec<PathBuf> {
        OPENED.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn record_scan(raw: &str) {
        SCANNED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(raw.to_owned());
    }

    #[doc(hidden)]
    pub fn scanned(raw: &str) -> bool {
        SCANNED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|seen| seen == raw)
    }

    static T3_READS: Mutex<Vec<(String, &'static str)>> = Mutex::new(Vec::new());

    /// One whole read of a T3 Code source: its `family` or its `survey`.
    pub(crate) fn record_t3_read(root: &Path, what: &'static str) {
        let mut reads = T3_READS.lock().unwrap_or_else(|p| p.into_inner());
        reads.push((root.to_string_lossy().into_owned(), what));
    }

    #[doc(hidden)]
    pub fn t3_reads(root: &str, what: &str) -> usize {
        let reads = T3_READS.lock().unwrap_or_else(|p| p.into_inner());
        let reads = reads
            .iter()
            .filter(|(path, read)| path == root && *read == what);
        reads.count()
    }

    /// Runs `swap` on this thread once a scan has checked its source and before it opens it.
    #[cfg(all(test, unix))]
    pub(crate) fn on_before_open(swap: impl FnOnce() + 'static) {
        BEFORE_OPEN.with(|hook| *hook.borrow_mut() = Some(Box::new(swap)));
    }

    pub(crate) fn before_open() {
        if let Some(swap) = BEFORE_OPEN.with(|hook| hook.borrow_mut().take()) {
            swap();
        }
    }
}

#[cfg(test)]
mod tests {
    use akort_daemon_kernel::test_support::TempDir;

    use super::*;

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn a_repo_swapped_for_another_tree_after_its_checks_is_never_walked() {
        let state = TempDir::new("import-race-repo-state");
        let parent = TempDir::new("import-race-repo-src");
        let root = fs::canonicalize(&parent.0).unwrap().join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        scan(SourceKind::Repo, root.to_str().unwrap(), &state.0).expect("unswapped root scans");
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
    fn a_root_recheck_ignores_child_writes_but_refuses_a_replaced_root_or_git_entry() {
        let state = TempDir::new("import-root-state");
        let parent = TempDir::new("import-root-src");
        let root = fs::canonicalize(&parent.0).unwrap().join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        let raw = root.to_str().unwrap();
        for kind in [SourceKind::Repo, SourceKind::Dir] {
            let before = scan(kind, raw, &state.0).unwrap();
            for n in 0..200 {
                fs::write(root.join(format!("{}-{n}", kind.as_str())), "x").unwrap();
            }
            assert!(unchanged(kind, &before.path, &before.fingerprint));
            let after = scan(kind, raw, &state.0).unwrap();
            assert!(before.fingerprint.same_source(kind, &after.fingerprint));
        }

        let repo = scan(SourceKind::Repo, raw, &state.0).unwrap();
        let dir = scan(SourceKind::Dir, raw, &state.0).unwrap();
        fs::rename(root.join(".git"), root.join("old-git")).unwrap();
        assert!(!unchanged(SourceKind::Repo, &repo.path, &repo.fingerprint));
        fs::create_dir(root.join(".git")).unwrap();
        assert!(!unchanged(SourceKind::Repo, &repo.path, &repo.fingerprint));
        assert!(unchanged(SourceKind::Dir, &dir.path, &dir.fingerprint));

        let moved = parent.0.join("moved");
        fs::rename(&root, &moved).unwrap();
        assert!(!unchanged(SourceKind::Dir, &dir.path, &dir.fingerprint));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&moved, &root).unwrap();
            assert!(!unchanged(SourceKind::Dir, &dir.path, &dir.fingerprint));
            fs::remove_file(&root).unwrap();
        }
        fs::create_dir_all(root.join(".git")).unwrap();
        assert!(!unchanged(SourceKind::Dir, &dir.path, &dir.fingerprint));

        #[cfg(unix)]
        {
            let outside = TempDir::new("import-git-outside");
            fs::create_dir_all(outside.0.join("real-git")).unwrap();
            let linked_git_repo = fs::canonicalize(&parent.0).unwrap().join("linked-git");
            fs::create_dir_all(&linked_git_repo).unwrap();
            std::os::unix::fs::symlink(outside.0.join("real-git"), linked_git_repo.join(".git"))
                .unwrap();
            assert!(
                scan(
                    SourceKind::Repo,
                    linked_git_repo.to_str().unwrap(),
                    &state.0
                )
                .is_err()
            );
        }
    }

    #[test]
    fn the_scan_hook_sees_a_direct_scan() {
        let state = TempDir::new("import-hook-state");
        let raw = "/nonexistent/akort-import-hook-probe";
        let _ = scan(SourceKind::Repo, raw, &state.0);
        assert!(hooks::scanned(raw));
    }
}
