// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only, denylist-gated migrators for T3 Code, Claude Code, and Codex CLI.

mod claude;
mod codex;
mod codex_toml;
mod dir;
mod header;
mod kept;
mod mcp;
mod nest;
mod plan;
mod session;
mod stream;
#[cfg(test)]
mod tests;
mod time;
mod title;
mod types;

use std::collections::BTreeMap;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

use super::source::{
    Fingerprint, Scan, SourceKind, contained_path, rejected, strip_windows_verbatim,
};
use super::t3;
use crate::error::{Rejection, invalid};
use nest::ChildMap;
use stream::SessionRoot;

pub(super) use dir::{Dir, Entry, Loaded, load_bounded, same_file, split};
pub use kept::{Keeper, KeptScans, scan_keeping};
pub(super) use mcp::parse_mcp_server;
pub(super) use plan::{canonical_or_trimmed_cwd, project_key_from_cwd};
pub(super) use session::{non_empty_str, scrubbed_turn};
pub(in crate::import) use stream::Feed;
pub use stream::{LoadedBatch, StreamRequest, Streamed};
pub(super) use title::{clip_clean, scrub_title};
pub use types::{
    LoadedThreadTurns, MigrationMcpServer, MigrationMcpTransport, MigrationPlan, MigrationProject,
    MigrationThread, MigrationTurn, OwnedSession, ProviderFamily,
};
#[cfg(test)]
pub(super) use types::{MigrationItemMeta, SessionHeader};

pub(crate) const MAX_IMPORT_ITEMS: usize = 500;
pub(crate) const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_ITEM_SOURCE_PATH_BYTES: usize = 1536;
const MAX_DEPTH: usize = 32;
const MAX_ENTRIES: usize = 20_000;
pub(super) const MAX_SNAPSHOT_DB_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const MAX_IMPORT_THREADS: usize = 250;
const MAX_PREVIEW_CLAUDE_SESSIONS: usize = 150;
const MAX_PREVIEW_CODEX_SESSIONS: usize = 150;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_JSONL_LINE_BYTES: usize = 512 * 1024;
const MAX_JSONL_TAIL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CODEX_INDEX_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_TITLE_BYTES: usize = 120;
pub(super) const MAX_DETAIL_BYTES: usize = 160;
pub(super) const UNTITLED_PROJECT_TITLE: &str = "Untitled project";
pub(super) const T3_DB: &str = "statev2.sqlite";
pub(super) const REDACTED: &str = "[redacted]";

/// What one scan of Claude Code or Codex found.
struct SessionScan {
    plan: MigrationPlan,
    version: String,
    /// The subagents of the threads in `plan`, for a load by the same scan.
    children: ChildMap,
}

/// A credential-bearing name: `secrets`, `.credentials.json`, `auth.json`, `.env`, `.env.*`, `*.key`, `*.pem`.
pub(crate) fn is_denylisted_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "secrets" | ".credentials.json" | "auth.json" | ".env"
    ) || lower.starts_with(".env.")
        || Path::new(&lower)
            .extension()
            .is_some_and(|ext| ext == "key" || ext == "pem")
}

/// True when any component of `path` is denylisted or non-UTF-8.
pub(crate) fn is_denylisted_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => name.to_str().is_none_or(is_denylisted_name),
        _ => false,
    })
}

pub(super) fn scan(kind: SourceKind, raw: &str, state_dir: &Path) -> Result<Scan, Rejection> {
    scan_and_load_snapshot(kind, raw, state_dir, &[], 0).map(|(scan, _)| scan)
}

/// A scan and the turns of all selected threads at once.
pub fn scan_and_load_snapshot(
    kind: SourceKind,
    raw: &str,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<(Scan, BTreeMap<String, LoadedThreadTurns>), Rejection> {
    let request = StreamRequest {
        thread_source_paths,
        max_messages_per_thread,
        first_batch: usize::MAX,
        later_batches: usize::MAX,
    };
    let mut scan = None;
    let mut loaded = BTreeMap::new();
    stream_snapshot(kind, raw, state_dir, &request, None, &mut |part| {
        match part {
            Streamed::Scan(found) => scan = Some(*found),
            Streamed::Threads(batch) => loaded.extend(batch.turns),
        }
        ControlFlow::Continue(())
    })?;
    Ok((scan.ok_or_else(invalid)?, loaded))
}

/// A contained source root that is no link, with what identifies it.
struct Root {
    dir: PathBuf,
    is_dir: bool,
    identity: (u64, u64),
    path: String,
}

impl Root {
    fn open(raw: &str, state_dir: &Path) -> Result<Self, Rejection> {
        let given = Path::new(raw);
        if is_denylisted_path(given) {
            return Err(invalid());
        }
        let dir = contained_path(given, state_dir).map_err(rejected)?;
        let meta = fs::symlink_metadata(&dir).map_err(|_| invalid())?;
        if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
            return Err(invalid());
        }
        Ok(Self {
            is_dir: meta.is_dir(),
            identity: root_identity(&dir, meta.is_dir())?,
            path: path_string(&dir)?,
            dir,
        })
    }
}

/// Gives `emit` the scan and then the selected threads in batches; a T3 Code scan of `keeper` is used instead of a new one.
pub fn stream_snapshot(
    kind: SourceKind,
    raw: &str,
    state_dir: &Path,
    request: &StreamRequest<'_>,
    keeper: Option<Keeper<'_>>,
    emit: &mut dyn FnMut(Streamed) -> ControlFlow<()>,
) -> Result<(), Rejection> {
    let root = Root::open(raw, state_dir)?;
    let mut feed = Feed {
        identity: root.identity,
        path: root.path.clone(),
        request,
        emit,
    };
    if kind == SourceKind::T3Code
        && let Some(keeper) = keeper
        && let Some(found) = keeper.find(&root)
    {
        let sessions = found.scan.migration.iter();
        let sessions = sessions.flat_map(|plan| &plan.owned_sessions);
        let sessions = sessions.cloned().collect();
        let (dir, source) = (&root.dir, &found.source);
        match t3::load_kept(dir, root.is_dir, state_dir, source, sessions, &mut feed) {
            Ok(t3::Reuse::Done) => return Ok(()),
            Ok(t3::Reuse::Mismatch(cause)) => {
                keeper.forget(&root.path);
                kept::log_full_scan(cause);
            }
            Err(rejection) => {
                // The next commit reads everything again instead of failing the same way.
                keeper.forget(&root.path);
                return Err(rejection);
            }
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    super::source::hooks::record_scan(raw);
    let mut budget = MAX_ENTRIES;
    let scanned = match kind {
        SourceKind::T3Code => {
            return t3::scan(&root.dir, root.is_dir, state_dir, &mut feed, false).map(drop);
        }
        SourceKind::ClaudeCode => claude::scan(&root.dir, root.is_dir, state_dir, &mut budget)?,
        SourceKind::Codex => codex::scan(&root.dir, root.is_dir, &mut budget)?,
        SourceKind::Repo | SourceKind::Dir | SourceKind::Session => return Err(invalid()),
    };
    let paths = feed.scanned(scanned.plan, &scanned.version)?;
    #[cfg(any(test, feature = "test-support"))]
    super::source::hooks::before_open();
    let children = &scanned.children;
    feed_sessions(kind, &root.dir, state_dir, children, &paths, &mut feed)
}

/// Live-safe root check: verifies canonical containment and root inode without rejecting WAL sidecars.
pub(super) fn unchanged(kind: SourceKind, path: &Path, expected: &Fingerprint) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || is_denylisted_path(path)
    {
        return false;
    }
    let Ok(canonical) = fs::canonicalize(path) else {
        return false;
    };
    if strip_windows_verbatim(&canonical) != strip_windows_verbatim(path) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
        return false;
    }
    let Ok((dev, ino)) = root_identity(path, meta.is_dir()) else {
        return false;
    };
    if (expected.dev != 0 || expected.ino != 0) && (dev, ino) != (expected.dev, expected.ino) {
        return false;
    }
    if kind != SourceKind::T3Code {
        return true;
    }
    let db = if meta.is_dir() {
        path.join(T3_DB)
    } else {
        path.to_path_buf()
    };
    if is_denylisted_path(&db) {
        return false;
    }
    fs::symlink_metadata(&db).is_ok_and(|m| !is_link(&m) && m.is_file())
}

/// The id or relative file of a thread in its source.
pub(super) fn thread_key(source_path: &str) -> Result<&str, Rejection> {
    source_path.strip_prefix("thread:").ok_or_else(invalid)
}

/// The load of Claude Code and Codex on its own, all threads at once.
#[cfg(test)]
fn load_snapshot_threads_turns(
    kind: SourceKind,
    source_root: &Path,
    state_dir: &Path,
    thread_source_paths: &[String],
    children: &ChildMap,
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    let request = StreamRequest {
        thread_source_paths,
        max_messages_per_thread,
        first_batch: usize::MAX,
        later_batches: usize::MAX,
    };
    let mut loaded = BTreeMap::new();
    let mut feed = Feed {
        path: path_string(source_root)?,
        identity: (0, 0),
        request: &request,
        emit: &mut |part| {
            if let Streamed::Threads(batch) = part {
                loaded.extend(batch.turns);
            }
            ControlFlow::Continue(())
        },
    };
    let paths = thread_source_paths;
    feed_sessions(kind, source_root, state_dir, children, paths, &mut feed)?;
    Ok(loaded)
}

/// Bounded message reader for Claude Code and Codex, which read their files again after the scan.
fn feed_sessions(
    kind: SourceKind,
    source_root: &Path,
    state_dir: &Path,
    children: &ChildMap,
    paths: &[String],
    feed: &mut Feed<'_>,
) -> Result<(), Rejection> {
    if paths.is_empty() {
        return Ok(());
    }
    if is_denylisted_path(source_root) {
        return Err(invalid());
    }
    let root = contained_path(source_root, state_dir).map_err(rejected)?;
    let meta = fs::symlink_metadata(&root).map_err(|_| invalid())?;
    if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
        return Err(invalid());
    }
    let source = SessionRoot {
        root: &root,
        is_dir: meta.is_dir(),
        children,
        max_messages: feed.request().max_messages_per_thread,
    };
    match kind {
        SourceKind::ClaudeCode => claude::feed_threads(&source, paths, feed),
        SourceKind::Codex => codex::feed_threads(&source, paths, feed),
        SourceKind::T3Code | SourceKind::Repo | SourceKind::Dir | SourceKind::Session => {
            Err(invalid())
        }
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn root_identity(path: &Path, is_dir: bool) -> Result<(u64, u64), Rejection> {
    use rustix::fs::{FileType, Mode, OFlags};

    let fd = if is_dir {
        crate::docs::open_root(path).map_err(|_| invalid())?
    } else {
        let (parent, name) = split(path)?;
        let dir = crate::docs::open_root(parent).map_err(|_| invalid())?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(|_| invalid())?
    };
    let stat = rustix::fs::fstat(&fd).map_err(|_| invalid())?;
    let expected = if is_dir {
        FileType::Directory
    } else {
        FileType::RegularFile
    };
    if FileType::from_raw_mode(stat.st_mode) != expected {
        return Err(invalid());
    }
    let lstat = fs::symlink_metadata(path).map_err(|_| invalid())?;
    use std::os::unix::fs::MetadataExt;
    if is_link(&lstat) || (stat.st_dev as u64, stat.st_ino as u64) != (lstat.dev(), lstat.ino()) {
        return Err(invalid());
    }
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(not(unix))]
fn root_identity(path: &Path, is_dir: bool) -> Result<(u64, u64), Rejection> {
    let meta = fs::symlink_metadata(path).map_err(|_| invalid())?;
    if is_link(&meta) || (is_dir && !meta.is_dir()) || (!is_dir && !meta.is_file()) {
        return Err(invalid());
    }
    #[cfg(windows)]
    if !is_dir {
        let file = super::source::open_no_reparse(path).map_err(|_| invalid())?;
        return super::source::file_identity(&file).ok_or_else(invalid);
    }
    Ok((0, 0))
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta.file_type().is_symlink()
    }
    #[cfg(not(unix))]
    {
        super::source::is_link(meta)
    }
}

fn path_string(path: &Path) -> Result<String, Rejection> {
    path.to_str().map(str::to_owned).ok_or_else(invalid)
}
