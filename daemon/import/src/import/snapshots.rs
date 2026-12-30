// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only, denylist-gated migrators for T3 Code, Claude Code, and Codex CLI.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::source::{
    Fingerprint, MAX_TURN_BYTES, Scan, ScannedItem, SourceKind, clip, contained_path, content_text,
    is_sensitive_key_name, rejected, scrub_session_text, strip_windows_verbatim,
};
use super::t3;
use super::umcode::{LoadedTree, SkippedMarker, TreeOutline};
use crate::error::{Rejection, invalid};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationProject {
    pub source_path: String,
    pub project_key: String,
    pub title: String,
    pub workspace_root: Option<String>,
    pub default_model: Option<String>,
    pub updated_at: Option<String>,
    /// The folders the source names for this project, before any link or worktree is resolved.
    pub folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationThread {
    pub source_path: String,
    pub thread_id: String,
    pub title: String,
    pub project_key: Option<String>,
    pub workspace_root: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub native_session_id: Option<String>,
    pub message_count: u32,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub detail: String,
    pub outline: TreeOutline,
    /// The folder the source names, before any link or worktree is resolved.
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationMcpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        safe_env: BTreeMap<String, String>,
    },
    Http {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationMcpServer {
    pub source_path: String,
    pub server_key: String,
    pub transport: MigrationMcpTransport,
    pub enabled_in_source: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationPreferences {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
}

impl MigrationPreferences {
    pub(super) fn is_empty(&self) -> bool {
        self.default_provider.is_none()
            && self.default_model.is_none()
            && self.default_effort.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationItemMeta {
    pub item_kind: String,
    pub title: String,
    pub detail: String,
    pub project_key: Option<String>,
    pub message_count: Option<u32>,
    pub workspace_root: Option<String>,
    pub updated_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    pub flavor: SourceKind,
    pub projects: Vec<MigrationProject>,
    pub threads: Vec<MigrationThread>,
    pub mcp_servers: Vec<MigrationMcpServer>,
    pub preferences: Option<MigrationPreferences>,
    pub item_meta: BTreeMap<String, MigrationItemMeta>,
    pub markers: Vec<SkippedMarker>,
    /// Every folder the source names, also of what is not importable; they decide where a deleted worktree leads.
    pub folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationTurn {
    pub role: String,
    pub text: String,
    pub fully_scrubbed: bool,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadedThreadTurns {
    pub turns: Vec<MigrationTurn>,
    pub truncated_earlier: usize,
    pub tree: Option<Box<LoadedTree>>,
    /// What the read that loaded an Umcode thread could not reach.
    pub notices: Vec<SkippedMarker>,
    /// Claude Code and Codex only: the header of the file the turns came from, `None` when it is no thread any more.
    pub session: Option<SessionHeader>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeader {
    pub thread_id: String,
    pub folder: Option<String>,
}

impl From<MigrationThread> for SessionHeader {
    fn from(thread: MigrationThread) -> Self {
        Self {
            thread_id: thread.thread_id,
            folder: thread.folder,
        }
    }
}

/// The folder as the source names it, with its canonical path.
fn named_folder(raw: Option<&Value>) -> Option<(String, String)> {
    let raw = non_empty_str(raw)?;
    Some((raw.to_owned(), canonical_or_trimmed_cwd(raw)?))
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

/// A scan and the turns of the selected threads; T3 Code databases are read once for both.
pub fn scan_and_load_snapshot(
    kind: SourceKind,
    raw: &str,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<(Scan, BTreeMap<String, LoadedThreadTurns>), Rejection> {
    #[cfg(any(test, feature = "test-support"))]
    super::source::hooks::record_scan(raw);
    let given = Path::new(raw);
    if is_denylisted_path(given) {
        return Err(invalid());
    }
    let root = contained_path(given, state_dir).map_err(rejected)?;
    let meta = fs::symlink_metadata(&root).map_err(|_| invalid())?;
    if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
        return Err(invalid());
    }
    let (dev, ino) = root_identity(&root, meta.is_dir())?;
    let path = path_string(&root)?;
    let mut budget = MAX_ENTRIES;
    let mut loaded = BTreeMap::new();
    let (plan, version) = match kind {
        SourceKind::T3Code => {
            let (paths, max) = (thread_source_paths, max_messages_per_thread);
            let scanned = t3::scan(&root, meta.is_dir(), state_dir, paths, max)?;
            loaded = scanned.loaded;
            (scanned.plan, scanned.version)
        }
        SourceKind::ClaudeCode => claude::scan(&root, meta.is_dir(), state_dir, &mut budget)?,
        SourceKind::Codex => codex::scan(&root, meta.is_dir(), &mut budget)?,
        SourceKind::Repo | SourceKind::Dir | SourceKind::Session => return Err(invalid()),
    };
    let (plan, items, digest) = finalize_plan(&path, plan, &version);
    if items.is_empty() {
        return Err(invalid());
    }
    if kind != SourceKind::T3Code {
        #[cfg(any(test, feature = "test-support"))]
        super::source::hooks::before_open();
        loaded = load_snapshot_threads_turns(
            kind,
            Path::new(&path),
            state_dir,
            thread_source_paths,
            max_messages_per_thread,
        )?;
    }
    let scan = Scan {
        path,
        resolved_workspace_root: None,
        resolved_fingerprint: None,
        fingerprint: Fingerprint {
            dev,
            ino,
            mtime_ns: 0,
            size: 0,
            digest,
        },
        turns: Vec::new(),
        items,
        migration: Some(plan),
    };
    Ok((scan, loaded))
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

/// Bounded message reader for Claude Code and Codex, which read their files again after the scan.
fn load_snapshot_threads_turns(
    kind: SourceKind,
    source_root: &Path,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    if thread_source_paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    if is_denylisted_path(source_root) {
        return Err(invalid());
    }
    let root = contained_path(source_root, state_dir).map_err(rejected)?;
    let meta = fs::symlink_metadata(&root).map_err(|_| invalid())?;
    if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
        return Err(invalid());
    }
    match kind {
        SourceKind::ClaudeCode => claude::load_threads_turns(
            &root,
            meta.is_dir(),
            thread_source_paths,
            max_messages_per_thread,
        ),
        SourceKind::Codex => codex::load_threads_turns(
            &root,
            meta.is_dir(),
            thread_source_paths,
            max_messages_per_thread,
        ),
        SourceKind::T3Code | SourceKind::Repo | SourceKind::Dir | SourceKind::Session => {
            Err(invalid())
        }
    }
}

/// Valid `google.protobuf.Timestamp` millisecond bounds: `0001-01-01T00:00:00Z`..=`9999-12-31T23:59:59.999Z`.
const MIN_TIMESTAMP_MS: i64 = -62_135_596_800_000;
const MAX_TIMESTAMP_MS: i64 = 253_402_300_799_999;

fn checked_timestamp_ms(ms: i64) -> Option<i64> {
    if !(MIN_TIMESTAMP_MS..=MAX_TIMESTAMP_MS).contains(&ms) {
        return None;
    }
    let secs = ms.checked_div_euclid(1_000)?;
    let sub_ms = u32::try_from(ms.checked_rem_euclid(1_000)?).ok()?;
    let nanos = sub_ms.checked_mul(1_000_000)?;
    chrono::DateTime::from_timestamp(secs, nanos)?;
    Some(ms)
}

fn timestamp_ms_to_rfc3339(ms: i64) -> Option<String> {
    let ms = checked_timestamp_ms(ms)?;
    let secs = ms.checked_div_euclid(1_000)?;
    let nanos = u32::try_from(ms.checked_rem_euclid(1_000)?)
        .ok()?
        .checked_mul(1_000_000)?;
    chrono::DateTime::from_timestamp(secs, nanos).map(|dt| dt.to_rfc3339())
}

fn checked_mtime_ns_to_ms(mtime_ns: i64) -> Option<i64> {
    if mtime_ns <= 0 {
        return None;
    }
    mtime_ns
        .checked_div_euclid(1_000_000)
        .and_then(checked_timestamp_ms)
}

fn parse_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return checked_timestamp_ms(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return checked_timestamp_ms(dt.and_utc().timestamp_millis());
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| checked_timestamp_ms(dt.and_utc().timestamp_millis()));
    }
    if let Ok(epoch) = trimmed.parse::<i64>() {
        if epoch.unsigned_abs() >= 100_000_000_000 {
            return checked_timestamp_ms(epoch);
        }
        if epoch > 0 {
            return epoch.checked_mul(1_000).and_then(checked_timestamp_ms);
        }
    }
    None
}

fn file_mtime_ms(file: &fs::File) -> Option<i64> {
    let modified = file.metadata().ok()?.modified().ok()?;
    let dur = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    let secs = i64::try_from(dur.as_secs()).ok()?;
    let ms = secs
        .checked_mul(1_000)?
        .checked_add(i64::from(dur.subsec_millis()))?;
    checked_timestamp_ms(ms)
}

fn latest_timestamp_rfc3339(candidates: impl IntoIterator<Item = Option<i64>>) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .filter_map(checked_timestamp_ms)
        .max()
        .and_then(timestamp_ms_to_rfc3339)
}

fn thread_updated_at_ms(thread: &MigrationThread) -> Option<i64> {
    thread
        .updated_at
        .as_deref()
        .and_then(parse_timestamp_ms)
        .or_else(|| thread.created_at.as_deref().and_then(parse_timestamp_ms))
}

fn finalize_plan(
    root: &str,
    mut plan: MigrationPlan,
    version: &str,
) -> (MigrationPlan, Vec<ScannedItem>, String) {
    let mut items = Vec::new();
    let mut item_meta = BTreeMap::new();
    let mut over_limit = 0usize;

    let mut project_max_updated_ms: HashMap<String, i64> = HashMap::new();
    for thread in &plan.threads {
        if let Some(key) = thread.project_key.as_deref()
            && let Some(ts_ms) = thread_updated_at_ms(thread)
        {
            project_max_updated_ms
                .entry(key.to_owned())
                .and_modify(|cur| *cur = (*cur).max(ts_ms))
                .or_insert(ts_ms);
        }
    }

    let mut push_item = |source_path: String, meta: MigrationItemMeta| -> bool {
        if items.len() >= MAX_IMPORT_ITEMS {
            over_limit += 1;
            return false;
        }
        if source_path.len() > MAX_ITEM_SOURCE_PATH_BYTES {
            let clipped = bounded(&source_path, "#skipped:path_too_long");
            items.push(ScannedItem {
                source_path: clipped,
                skipped: true,
            });
            return false;
        }
        item_meta.insert(source_path.clone(), meta);
        items.push(ScannedItem {
            source_path,
            skipped: false,
        });
        true
    };

    plan.projects.retain(|project| {
        let workspace_root = project
            .workspace_root
            .as_deref()
            .and_then(validate_workspace_root);
        let detail = workspace_root
            .clone()
            .or_else(|| project.default_model.clone())
            .unwrap_or_default();
        let own_ts = project.updated_at.as_deref().and_then(parse_timestamp_ms);
        let updated_at_ms = match (
            project_max_updated_ms.get(&project.project_key).copied(),
            own_ts,
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
        .and_then(checked_timestamp_ms);
        push_item(
            project.source_path.clone(),
            MigrationItemMeta {
                item_kind: "project".into(),
                title: project.title.clone(),
                detail: clip_clean(&detail, MAX_DETAIL_BYTES),
                project_key: Some(project.project_key.clone()),
                message_count: None,
                workspace_root,
                updated_at_ms,
            },
        )
    });

    plan.threads.retain(|thread| {
        push_item(
            thread.source_path.clone(),
            MigrationItemMeta {
                item_kind: "thread".into(),
                title: thread.title.clone(),
                detail: clip_clean(&thread.detail, MAX_DETAIL_BYTES),
                project_key: thread.project_key.clone(),
                message_count: Some(thread.message_count),
                workspace_root: thread
                    .workspace_root
                    .as_deref()
                    .and_then(validate_workspace_root),
                updated_at_ms: thread_updated_at_ms(thread),
            },
        )
    });

    plan.mcp_servers.retain(|server| {
        push_item(
            server.source_path.clone(),
            MigrationItemMeta {
                item_kind: "mcp_server".into(),
                title: server.server_key.clone(),
                detail: clip_clean(&server.detail, MAX_DETAIL_BYTES),
                project_key: None,
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            },
        )
    });

    if let Some(prefs) = &plan.preferences {
        let mut parts = Vec::new();
        if let Some(provider) = &prefs.default_provider {
            parts.push(provider.as_str());
        }
        if let Some(model) = &prefs.default_model {
            parts.push(model.as_str());
        }
        if let Some(effort) = &prefs.default_effort {
            parts.push(effort.as_str());
        }
        let kept = push_item(
            "preferences:default".into(),
            MigrationItemMeta {
                item_kind: "preferences".into(),
                title: "Default model preferences".into(),
                detail: clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES),
                project_key: None,
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            },
        );
        if !kept {
            plan.preferences = None;
        }
    }

    if over_limit > 0 {
        items.push(ScannedItem {
            source_path: bounded(root, &format!("#skipped:over_limit:{over_limit}")),
            skipped: true,
        });
    }

    for marker in &plan.markers {
        let source_path = bounded(&marker.source_path, "");
        item_meta.insert(
            source_path.clone(),
            MigrationItemMeta {
                item_kind: marker.item_kind.into(),
                title: clip_clean(&marker.title, MAX_TITLE_BYTES),
                detail: String::new(),
                project_key: None,
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            },
        );
        items.push(ScannedItem {
            source_path,
            skipped: true,
        });
    }

    let mut hasher = Sha256::new();
    hasher.update(plan.flavor.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(version.as_bytes());
    hasher.update([0]);
    for item in &items {
        hasher.update(item.source_path.as_bytes());
        hasher.update([0, u8::from(item.skipped)]);
        if let Some(meta) = item_meta.get(&item.source_path) {
            hasher.update(meta.item_kind.as_bytes());
            hasher.update([0]);
        }
    }
    let digest = hex::encode(hasher.finalize());
    plan.item_meta = item_meta;
    (plan, items, digest)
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

fn bounded(prefix: &str, suffix: &str) -> String {
    let mut end = prefix
        .len()
        .min(MAX_ITEM_SOURCE_PATH_BYTES.saturating_sub(suffix.len()));
    while !prefix.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &prefix[..end])
}

fn path_string(path: &Path) -> Result<String, Rejection> {
    path.to_str().map(str::to_owned).ok_or_else(invalid)
}

pub(super) fn clip_clean(raw: &str, max_bytes: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(collapsed, max_bytes)
}

fn validate_workspace_root(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(raw.to_owned())
}

pub(super) fn canonical_or_trimmed_cwd(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = akort_proto::normalize_folder_path(raw);
    let trimmed = Some(trimmed.as_str()).filter(|path| *path != "/")?;
    validate_workspace_root(trimmed)?;
    if akort_host_fs::worktree::is_agent_scratch_spelling(trimmed) {
        return Some(trimmed.to_owned());
    }
    if let Ok(canon) = fs::canonicalize(trimmed)
        && let Some(s) = canon.to_str()
    {
        return validate_workspace_root(akort_proto::strip_windows_verbatim_drive(s));
    }
    Some(trimmed.to_owned())
}

pub(super) fn project_key_from_cwd(cwd: &str) -> (String, String) {
    akort_host_fs::worktree::deterministic_cwd_project_key(cwd)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Entry {
    Dir,
    File,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirEntry {
    name: String,
    kind: Entry,
    size: u64,
    mtime_ns: i64,
}

type Entries = Vec<DirEntry>;

fn has(entries: &Entries, name: &str, kind: Entry) -> bool {
    entries.iter().any(|e| e.name == name && e.kind == kind)
}

fn guard(path: &Path) -> Result<(), Rejection> {
    if is_denylisted_path(path) {
        return Err(invalid());
    }
    #[cfg(any(test, feature = "test-support"))]
    super::source::hooks::record_opened_path(path);
    Ok(())
}

pub(super) enum Loaded {
    Bytes(Vec<u8>),
    TooLarge,
}

pub(super) fn load_bounded(file: fs::File, max_bytes: usize) -> Result<Loaded, Rejection> {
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
fn read_bounded_line<R: BufRead>(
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
mod dir {
    use std::fs;
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    use super::{DirEntry, Entries, Entry, guard, is_denylisted_name};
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
        pub(super) fn entries(&self, budget: &mut usize) -> Result<Entries, Rejection> {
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

        pub(super) fn open_relative_file(&self, rel: &str) -> Result<fs::File, Rejection> {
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
mod dir {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{DirEntry, Entries, Entry, guard, is_denylisted_name, is_link};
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

        pub(super) fn entries(&self, budget: &mut usize) -> Result<Entries, Rejection> {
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

        pub(super) fn open_relative_file(&self, rel: &str) -> Result<fs::File, Rejection> {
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

pub(super) use dir::{Dir, same_file};

pub(super) fn split(path: &Path) -> Result<(&Path, &str), Rejection> {
    match (
        path.parent(),
        path.file_name().and_then(|name| name.to_str()),
    ) {
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(invalid()),
    }
}

const MCP_FIELDS: [&str; 5] = ["command", "args", "url", "type", "transport"];

fn redact_flag_values(args: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args.iter().filter_map(Value::as_str) {
        if redact_next {
            out.push(Value::from(REDACTED));
            redact_next = false;
            continue;
        }
        redact_next = arg.starts_with('-') && !arg.contains('=') && is_sensitive_key_name(arg);
        out.push(Value::from(arg));
    }
    out
}

pub(super) fn scrub_title(raw: &str) -> String {
    let scrubbed = scrub_session_text(raw);
    if scrubbed.fully_scrubbed {
        scrubbed.text
    } else {
        "[Redacted title]".to_owned()
    }
}

fn scrub_http_url_for_transport(raw: &str) -> String {
    let scrubbed = scrub_session_text(raw);
    if scrubbed.fully_scrubbed {
        scrubbed.text
    } else {
        REDACTED.to_owned()
    }
}

fn sanitize_http_url_for_detail(raw: &str) -> String {
    let without_frag = raw.split_once('#').map_or(raw, |(head, _)| head);
    let without_query = without_frag
        .split_once('?')
        .map_or(without_frag, |(head, _)| head);
    let stripped = if let Some(scheme_pos) = without_query.find("://") {
        let after_scheme = scheme_pos + 3;
        let rest = &without_query[after_scheme..];
        let auth_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            format!(
                "{}{}{}",
                &without_query[..after_scheme],
                &authority[at + 1..],
                &rest[auth_end..]
            )
        } else {
            without_query.to_owned()
        }
    } else {
        let auth_end = without_query.find('/').unwrap_or(without_query.len());
        let authority = &without_query[..auth_end];
        if let Some(at) = authority.rfind('@') {
            format!("{}{}", &authority[at + 1..], &without_query[auth_end..])
        } else {
            without_query.to_owned()
        }
    };
    let scrubbed = scrub_session_text(&stripped);
    if scrubbed.fully_scrubbed {
        scrubbed.text
    } else {
        REDACTED.to_owned()
    }
}

fn scrub_mcp_args(args: Option<&Value>) -> Vec<String> {
    let Some(items) = args.and_then(Value::as_array) else {
        return Vec::new();
    };
    redact_flag_values(items)
        .into_iter()
        .filter_map(|v| {
            v.as_str().map(|s| {
                let scrubbed = scrub_session_text(s);
                if scrubbed.fully_scrubbed {
                    scrubbed.text
                } else {
                    REDACTED.to_owned()
                }
            })
        })
        .collect()
}

fn is_safe_stdio_env_key(key: &str) -> bool {
    matches!(
        key,
        "PATH" | "HOME" | "LANG" | "TZ" | "RUST_LOG" | "NODE_ENV" | "NO_COLOR"
    ) || key.starts_with("LC_")
}

fn is_clean_safe_env_value(val: &str) -> bool {
    let scrubbed = scrub_session_text(val);
    scrubbed.fully_scrubbed && scrubbed.text == val
}

fn extract_safe_stdio_env(env: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(env) = env else {
        return out;
    };
    match env {
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(val) = v.as_str()
                    && is_safe_stdio_env_key(k)
                    && !val.is_empty()
                    && is_clean_safe_env_value(val)
                {
                    out.insert(k.clone(), val.to_owned());
                }
            }
        }
        Value::Array(vars) => {
            for entry in vars {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                if obj.get("sensitive").and_then(Value::as_bool) == Some(true)
                    || obj.get("valueRedacted").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                if let (Some(name), Some(val)) = (
                    obj.get("name").and_then(Value::as_str),
                    obj.get("value").and_then(Value::as_str),
                ) && is_safe_stdio_env_key(name)
                    && !val.is_empty()
                    && is_clean_safe_env_value(val)
                {
                    out.insert(name.to_owned(), val.to_owned());
                }
            }
        }
        _ => {}
    }
    out
}

pub(super) fn parse_mcp_server(
    source_path: String,
    server_key: String,
    def: &Value,
) -> Option<MigrationMcpServer> {
    let obj = def.as_object()?;
    let disabled = obj.get("disabled").and_then(Value::as_bool) == Some(true);
    let enabled_in_source = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(!disabled);

    let transport_obj = obj.get("transport").and_then(Value::as_object);
    let transport = if let Some(t) = transport_obj {
        let kind = t
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        if kind.as_deref() == Some("stdio") || (kind.is_none() && t.get("command").is_some()) {
            let command = t.get("command").and_then(Value::as_str)?.trim();
            if command.is_empty() {
                return None;
            }
            MigrationMcpTransport::Stdio {
                command: command.to_owned(),
                args: scrub_mcp_args(t.get("args")),
                safe_env: extract_safe_stdio_env(t.get("env")),
            }
        } else if matches!(
            kind.as_deref(),
            Some("http" | "sse" | "streamable_http" | "streamable-http")
        ) || t.get("url").is_some()
        {
            let url = t.get("url").and_then(Value::as_str)?.trim();
            if url.is_empty() {
                return None;
            }
            MigrationMcpTransport::Http {
                url: scrub_http_url_for_transport(url),
            }
        } else {
            return None;
        }
    } else if let Some(command) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        MigrationMcpTransport::Stdio {
            command: command.to_owned(),
            args: scrub_mcp_args(obj.get("args")),
            safe_env: extract_safe_stdio_env(obj.get("env")),
        }
    } else {
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        MigrationMcpTransport::Http {
            url: scrub_http_url_for_transport(url),
        }
    };

    let detail = match &transport {
        MigrationMcpTransport::Stdio { command, args, .. } => {
            if args.is_empty() {
                format!("stdio · {command}")
            } else {
                clip_clean(
                    &format!("stdio · {command} {}", args.join(" ")),
                    MAX_DETAIL_BYTES,
                )
            }
        }
        MigrationMcpTransport::Http { url } => {
            let safe_url = sanitize_http_url_for_detail(url);
            clip_clean(&format!("http · {safe_url}"), MAX_DETAIL_BYTES)
        }
    };

    Some(MigrationMcpServer {
        source_path,
        server_key,
        transport,
        enabled_in_source,
        detail,
    })
}

pub(super) fn push_mcp_server(out: &mut Vec<MigrationMcpServer>, server: MigrationMcpServer) {
    if !out.iter().any(|s| s.source_path == server.source_path) {
        out.push(server);
    }
}

pub(super) fn scrubbed_turn(
    role: &str,
    text: &str,
    created_at: Option<String>,
) -> Option<MigrationTurn> {
    if text.trim().is_empty() {
        return None;
    }
    let scrubbed = scrub_session_text(text);
    Some(MigrationTurn {
        role: role.to_owned(),
        text: clip(scrubbed.text, MAX_TURN_BYTES),
        fully_scrubbed: scrubbed.fully_scrubbed,
        created_at,
    })
}

struct RawTurn {
    role: &'static str,
    text: String,
    created_at: Option<String>,
}

fn push_raw_ring(
    ring: &mut VecDeque<RawTurn>,
    total: &mut usize,
    cap: usize,
    role: &'static str,
    text: String,
    created_at: Option<String>,
) {
    if text.trim().is_empty() {
        return;
    }
    *total += 1;
    if cap == 0 {
        return;
    }
    if ring.len() == cap {
        ring.pop_front();
    }
    ring.push_back(RawTurn {
        role,
        text,
        created_at,
    });
}

fn tail_jsonl_reader(mut file: fs::File) -> Result<(BufReader<fs::File>, bool), Rejection> {
    let len = file.metadata().map_err(|_| invalid())?.len();
    let mut sought = false;
    if len > MAX_JSONL_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - MAX_JSONL_TAIL_BYTES))
            .map_err(|_| invalid())?;
        sought = true;
    }
    let mut reader = BufReader::new(file);
    if sought {
        let mut discard = Vec::new();
        read_bounded_line(&mut reader, &mut discard, 0).map_err(|_| invalid())?;
    }
    Ok((reader, sought))
}

#[derive(Debug, Clone)]
struct SessionCandidate {
    rel_path: String,
    mtime_ns: i64,
    size: u64,
}

fn sort_and_cap_candidates(candidates: &mut Vec<SessionCandidate>, cap: usize) {
    candidates.sort_by(|a, b| {
        b.mtime_ns
            .cmp(&a.mtime_ns)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    candidates.truncate(cap);
}

fn file_stem_of(rel_path: &str) -> String {
    Path::new(rel_path)
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(rel_path)
        .to_owned()
}

pub(super) fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

use super::worktree_collapse::resolve_thread_workspaces;

mod claude {
    use super::*;

    const VERSION: &str = "claude_code.jsonl.v2";

    pub(super) fn scan(
        root: &Path,
        is_dir: bool,
        state_dir: &Path,
        budget: &mut usize,
    ) -> Result<(MigrationPlan, String), Rejection> {
        let mut plan = MigrationPlan {
            flavor: SourceKind::ClaudeCode,
            projects: Vec::new(),
            threads: Vec::new(),
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
            markers: Vec::new(),
            folders: Vec::new(),
        };

        if !is_dir {
            let (parent, name) = split(root)?;
            let dir = Dir::open(parent)?;
            let size = dir.stat(name).map_or(0, |(_, s)| s);
            if let Some(thread) = preview_session_file(&dir, name, size, None)? {
                plan.threads.push(thread);
            }
            resolve_thread_workspaces(&mut plan);
            return Ok((plan, VERSION.into()));
        }

        let dir = Dir::open(root)?;
        let entries = dir.entries(budget)?;

        for config in ["settings.json", ".claude.json"] {
            if has(&entries, config, Entry::File) {
                parse_config_file(&dir, config, config == "settings.json", &mut plan)?;
            }
        }
        if root.file_name() == Some(OsStr::new(".claude"))
            && let Some(parent) = root.parent()
        {
            read_sibling_claude_json(parent, state_dir, &mut plan);
        }

        let mut candidates = Vec::new();
        for entry in &entries {
            if entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl") {
                candidates.push(SessionCandidate {
                    rel_path: entry.name.clone(),
                    mtime_ns: entry.mtime_ns,
                    size: entry.size,
                });
            }
        }
        if *budget > 0 && has(&entries, "projects", Entry::Dir) {
            let projects = dir.child("projects")?;
            for proj in projects.entries(budget)? {
                if *budget == 0 {
                    break;
                }
                if proj.kind != Entry::Dir || proj.name == "subagents" {
                    continue;
                }
                let Ok(project_dir) = projects.child(&proj.name) else {
                    continue;
                };
                for entry in project_dir.entries(budget)? {
                    if entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl")
                    {
                        candidates.push(SessionCandidate {
                            rel_path: format!("projects/{}/{}", proj.name, entry.name),
                            mtime_ns: entry.mtime_ns,
                            size: entry.size,
                        });
                    }
                }
            }
        }

        sort_and_cap_candidates(&mut candidates, MAX_PREVIEW_CLAUDE_SESSIONS);
        for candidate in candidates {
            if let Some(thread) = preview_session_file(
                &dir,
                &candidate.rel_path,
                candidate.size,
                Some(candidate.mtime_ns),
            )? {
                plan.threads.push(thread);
            }
        }
        resolve_thread_workspaces(&mut plan);
        Ok((plan, VERSION.into()))
    }

    fn read_sibling_claude_json(parent: &Path, state_dir: &Path, plan: &mut MigrationPlan) {
        let sibling = parent.join(".claude.json");
        if is_denylisted_path(&sibling) || contained_path(&sibling, state_dir).is_err() {
            return;
        }
        let Ok(parent_dir) = Dir::open(parent) else {
            return;
        };
        let Ok(file) = parent_dir.open_file(".claude.json") else {
            return;
        };
        if !same_file(&file, &sibling) {
            return;
        }
        if let Ok(Loaded::Bytes(bytes)) = load_bounded(file, MAX_RECORD_BYTES) {
            extract_claude_config(&bytes, false, plan);
        }
    }

    fn parse_config_file(
        dir: &Dir,
        name: &str,
        is_settings: bool,
        plan: &mut MigrationPlan,
    ) -> Result<(), Rejection> {
        let file = dir.open_file(name)?;
        if let Loaded::Bytes(bytes) = load_bounded(file, MAX_RECORD_BYTES)? {
            extract_claude_config(&bytes, is_settings, plan);
        }
        Ok(())
    }

    fn extract_claude_config(bytes: &[u8], is_settings: bool, plan: &mut MigrationPlan) {
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        if let Some(servers) = value.get("mcpServers").and_then(Value::as_object) {
            for (name, def) in servers {
                if let Some(server) = parse_mcp_server(format!("mcp:{name}"), name.clone(), def) {
                    push_mcp_server(&mut plan.mcp_servers, server);
                }
            }
        }
        if let Some(projects) = value.get("projects").and_then(Value::as_object) {
            for (project_path, cfg) in projects {
                let Some(servers) = cfg.get("mcpServers").and_then(Value::as_object) else {
                    continue;
                };
                let (proj_key, _) = project_key_from_cwd(project_path);
                for (name, def) in servers {
                    let already_named = plan
                        .mcp_servers
                        .iter()
                        .any(|s| s.source_path == format!("mcp:{name}"));
                    let source_path = if already_named {
                        format!("mcp:{proj_key}:{name}")
                    } else {
                        format!("mcp:{name}")
                    };
                    if let Some(server) = parse_mcp_server(source_path, name.clone(), def) {
                        push_mcp_server(&mut plan.mcp_servers, server);
                    }
                }
            }
        }
        if is_settings {
            let model = non_empty_str(value.get("model")).map(str::to_owned);
            let effort = non_empty_str(value.get("effort"))
                .or_else(|| non_empty_str(value.get("reasoningEffort")))
                .map(str::to_owned);
            if model.is_some() || effort.is_some() {
                let prefs = plan.preferences.get_or_insert_with(Default::default);
                if prefs.default_provider.is_none() {
                    prefs.default_provider = Some("claude".into());
                }
                if prefs.default_model.is_none() {
                    prefs.default_model = model;
                }
                if prefs.default_effort.is_none() {
                    prefs.default_effort = effort;
                }
            }
        }
    }

    fn preview_session_file(
        dir: &Dir,
        rel_path: &str,
        file_size: u64,
        mtime_ns: Option<i64>,
    ) -> Result<Option<MigrationThread>, Rejection> {
        let Ok(file) = dir.open_relative_file(rel_path) else {
            return Ok(None);
        };
        Ok(session_thread(&file, rel_path, file_size, mtime_ns))
    }

    /// The thread as the bounded start of its opened file tells it.
    fn session_thread(
        file: &fs::File,
        rel_path: &str,
        file_size: u64,
        mtime_ns: Option<i64>,
    ) -> Option<MigrationThread> {
        let file_mtime =
            super::file_mtime_ms(file).or_else(|| mtime_ns.and_then(super::checked_mtime_ns_to_ms));
        let mut reader = BufReader::new(Read::take(file, MAX_HEADER_BYTES as u64));
        let mut line_buf = Vec::new();
        let mut session_id: Option<String> = None;
        let mut cwd: Option<(String, String)> = None;
        let mut model: Option<String> = None;
        let mut first_user: Option<String> = None;
        let mut created_at: Option<String> = None;
        let mut updated_at: Option<String> = None;
        let mut message_count: u32 = 0;
        let mut saw_valid_json = false;

        while let Ok(Some(oversized)) =
            read_bounded_line(&mut reader, &mut line_buf, MAX_HEADER_BYTES)
        {
            if oversized || line_buf.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if !value.is_object() {
                continue;
            }
            saw_valid_json = true;
            if session_id.is_none() {
                session_id = non_empty_str(value.get("sessionId")).map(str::to_owned);
            }
            if cwd.is_none() {
                cwd = named_folder(value.get("cwd"));
            }
            if let Some(ts) = non_empty_str(value.get("timestamp")) {
                if created_at.is_none() {
                    created_at = Some(ts.to_owned());
                }
                updated_at = Some(ts.to_owned());
            }
            let message = value
                .get("message")
                .filter(|m| m.is_object())
                .unwrap_or(&value);
            if model.is_none() {
                model = non_empty_str(message.get("model")).map(str::to_owned);
            }
            let role = message
                .get("role")
                .or_else(|| value.get("type"))
                .and_then(Value::as_str);
            if matches!(role, Some("user" | "assistant")) {
                let body = content_text(message.get("content"));
                if !body.trim().is_empty() {
                    message_count = message_count.saturating_add(1);
                    if role == Some("user") && first_user.is_none() {
                        let scrubbed = scrub_title(&body);
                        let snippet = clip_clean(&scrubbed, MAX_TITLE_BYTES);
                        if !snippet.is_empty() {
                            first_user = Some(snippet);
                        }
                    }
                }
            }
        }

        if !saw_valid_json {
            return None;
        }
        if message_count == 0 {
            if file_size > MAX_HEADER_BYTES as u64 && (session_id.is_some() || cwd.is_some()) {
                message_count = 1;
            } else {
                return None;
            }
        }

        let (folder, cwd) = cwd.unzip();
        let stem = file_stem_of(rel_path);
        let thread_id = session_id.clone().unwrap_or_else(|| stem.clone());
        let header_ms = updated_at
            .as_deref()
            .and_then(super::parse_timestamp_ms)
            .or_else(|| created_at.as_deref().and_then(super::parse_timestamp_ms));
        let updated_at = super::latest_timestamp_rfc3339([header_ms, file_mtime]);
        let title = first_user.unwrap_or(stem);
        let detail = match (&model, &cwd) {
            (Some(m), Some(c)) => format!("claude · {m} · {c}"),
            (Some(m), None) => format!("claude · {m}"),
            (None, Some(c)) => format!("claude · {c}"),
            (None, None) => "claude".into(),
        };

        Some(MigrationThread {
            source_path: format!("thread:{rel_path}"),
            thread_id,
            title,
            project_key: None,
            workspace_root: cwd,
            provider: Some("claude".into()),
            model,
            native_session_id: session_id,
            message_count,
            created_at,
            updated_at,
            detail: clip_clean(&detail, MAX_DETAIL_BYTES),
            outline: TreeOutline::default(),
            folder,
        })
    }

    pub(super) fn load_threads_turns(
        root: &Path,
        is_dir: bool,
        thread_source_paths: &[String],
        max_messages_per_thread: usize,
    ) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
        let mut out = BTreeMap::new();
        if !is_dir {
            let (parent, name) = split(root)?;
            let dir = Dir::open(parent)?;
            for requested in thread_source_paths {
                if thread_key(requested)? == name {
                    let file = dir.open_file(name)?;
                    out.insert(
                        requested.clone(),
                        load_session(file, name, max_messages_per_thread)?,
                    );
                }
            }
            return Ok(out);
        }

        let dir = Dir::open(root)?;
        for requested in thread_source_paths {
            let rel = thread_key(requested)?;
            if let Ok(file) = dir.open_relative_file(rel) {
                out.insert(
                    requested.clone(),
                    load_session(file, rel, max_messages_per_thread)?,
                );
            }
        }
        Ok(out)
    }

    /// Header and turns of one opened file, so that the folder belongs to the turns.
    fn load_session(
        mut file: fs::File,
        rel_path: &str,
        max_messages_per_thread: usize,
    ) -> Result<LoadedThreadTurns, Rejection> {
        let size = file.metadata().map_err(|_| invalid())?.len();
        let session = session_thread(&file, rel_path, size, None).map(SessionHeader::from);
        file.rewind().map_err(|_| invalid())?;
        Ok(LoadedThreadTurns {
            session,
            ..stream_turns(file, max_messages_per_thread)?
        })
    }

    fn stream_turns(
        file: fs::File,
        max_messages_per_thread: usize,
    ) -> Result<LoadedThreadTurns, Rejection> {
        let (mut reader, sought) = tail_jsonl_reader(file)?;
        let mut line_buf = Vec::new();
        let mut ring = VecDeque::with_capacity(max_messages_per_thread.min(1024));
        let mut total = 0usize;

        while let Some(oversized) =
            read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES)
                .map_err(|_| invalid())?
        {
            if oversized || line_buf.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if !value.is_object() {
                continue;
            }
            let message = value
                .get("message")
                .filter(|m| m.is_object())
                .unwrap_or(&value);
            let role = match message
                .get("role")
                .or_else(|| value.get("type"))
                .and_then(Value::as_str)
            {
                Some("user") => "user",
                Some("assistant") => "assistant",
                _ => continue,
            };
            let created_at = non_empty_str(value.get("timestamp")).map(str::to_owned);
            let body = content_text(message.get("content"));
            push_raw_ring(
                &mut ring,
                &mut total,
                max_messages_per_thread,
                role,
                body,
                created_at,
            );
        }

        let truncated_earlier = total
            .saturating_sub(ring.len())
            .saturating_add(usize::from(sought));
        let turns = ring
            .into_iter()
            .filter_map(|raw| scrubbed_turn(raw.role, &raw.text, raw.created_at))
            .collect();
        Ok(LoadedThreadTurns {
            turns,
            truncated_earlier,
            tree: None,
            notices: Vec::new(),
            session: None,
        })
    }
}

mod codex {
    use super::*;

    const VERSION: &str = "codex.rollout.v2";

    pub(super) fn scan(
        root: &Path,
        is_dir: bool,
        budget: &mut usize,
    ) -> Result<(MigrationPlan, String), Rejection> {
        let mut plan = MigrationPlan {
            flavor: SourceKind::Codex,
            projects: Vec::new(),
            threads: Vec::new(),
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
            markers: Vec::new(),
            folders: Vec::new(),
        };

        if !is_dir {
            let (parent, name) = split(root)?;
            let dir = Dir::open(parent)?;
            let size = dir.stat(name).map_or(0, |(_, s)| s);
            let empty_index = HashMap::new();
            if let Some(thread) = preview_rollout_file(&dir, name, size, None, &empty_index)? {
                plan.threads.push(thread);
            }
            resolve_thread_workspaces(&mut plan);
            return Ok((plan, VERSION.into()));
        }

        let dir = Dir::open(root)?;
        let entries = dir.entries(budget)?;

        if has(&entries, "config.toml", Entry::File) {
            let file = dir.open_file("config.toml")?;
            if let Loaded::Bytes(bytes) = load_bounded(file, MAX_RECORD_BYTES)?
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                let (servers, prefs) = parse_config_toml(text);
                for (name, def) in servers {
                    if let Some(server) = parse_mcp_server(format!("mcp:{name}"), name, &def) {
                        push_mcp_server(&mut plan.mcp_servers, server);
                    }
                }
                if !prefs.is_empty() {
                    plan.preferences = Some(prefs);
                }
            }
        }

        let mut index = HashMap::new();
        if has(&entries, "session_index.jsonl", Entry::File)
            && let Ok(file) = dir.open_file("session_index.jsonl")
        {
            read_session_index(file, &mut index);
        }

        let mut candidates = Vec::new();
        for entry in &entries {
            if entry.kind == Entry::File
                && entry.size > 0
                && entry.name.ends_with(".jsonl")
                && entry.name != "session_index.jsonl"
            {
                candidates.push(SessionCandidate {
                    rel_path: entry.name.clone(),
                    mtime_ns: entry.mtime_ns,
                    size: entry.size,
                });
            }
        }
        if *budget > 0 && has(&entries, "sessions", Entry::Dir) {
            collect_sessions(
                &dir.child("sessions")?,
                "sessions",
                1,
                budget,
                &mut candidates,
            )?;
        }

        sort_and_cap_candidates(&mut candidates, MAX_PREVIEW_CODEX_SESSIONS);
        for candidate in candidates {
            if let Some(thread) = preview_rollout_file(
                &dir,
                &candidate.rel_path,
                candidate.size,
                Some(candidate.mtime_ns),
                &index,
            )? {
                plan.threads.push(thread);
            }
        }
        resolve_thread_workspaces(&mut plan);
        Ok((plan, VERSION.into()))
    }

    fn collect_sessions(
        dir: &Dir,
        prefix: &str,
        depth: usize,
        budget: &mut usize,
        out: &mut Vec<SessionCandidate>,
    ) -> Result<(), Rejection> {
        if *budget == 0 {
            return Ok(());
        }
        let entries = dir.entries(budget)?;
        for entry in &entries {
            if entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl") {
                out.push(SessionCandidate {
                    rel_path: format!("{prefix}/{}", entry.name),
                    mtime_ns: entry.mtime_ns,
                    size: entry.size,
                });
            }
        }
        for entry in &entries {
            if *budget == 0 {
                break;
            }
            if entry.kind == Entry::Dir {
                if depth + 1 > MAX_DEPTH {
                    continue;
                }
                if let Ok(child) = dir.child(&entry.name) {
                    collect_sessions(
                        &child,
                        &format!("{prefix}/{}", entry.name),
                        depth + 1,
                        budget,
                        out,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn read_session_index(file: fs::File, out: &mut HashMap<String, (String, Option<String>)>) {
        let mut reader = BufReader::new(file.take(MAX_CODEX_INDEX_BYTES as u64));
        let mut line_buf = Vec::new();
        while let Ok(Some(oversized)) =
            read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES)
        {
            if oversized || line_buf.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
                continue;
            };
            let Some(id) =
                non_empty_str(value.get("id")).or_else(|| non_empty_str(value.get("session_id")))
            else {
                continue;
            };
            let Some(title) = non_empty_str(value.get("thread_name"))
                .or_else(|| non_empty_str(value.get("title")))
                .or_else(|| non_empty_str(value.get("name")))
            else {
                continue;
            };
            let updated_at = non_empty_str(value.get("updated_at")).map(str::to_owned);
            let scrubbed = scrub_title(title);
            let clean = clip_clean(&scrubbed, MAX_TITLE_BYTES);
            if !clean.is_empty() {
                out.insert(id.to_owned(), (clean, updated_at));
            }
        }
    }

    fn text_of(content: Option<&Value>) -> String {
        match content {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter(|block| {
                    matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("input_text" | "output_text" | "text")
                    )
                })
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    fn role_str(value: &Value) -> Option<&'static str> {
        match value.get("role").and_then(Value::as_str) {
            Some("user") => Some("user"),
            Some("assistant") => Some("assistant"),
            _ => None,
        }
    }

    fn preview_rollout_file(
        dir: &Dir,
        rel_path: &str,
        file_size: u64,
        mtime_ns: Option<i64>,
        index: &HashMap<String, (String, Option<String>)>,
    ) -> Result<Option<MigrationThread>, Rejection> {
        let Ok(file) = dir.open_relative_file(rel_path) else {
            return Ok(None);
        };
        Ok(rollout_thread(&file, rel_path, file_size, mtime_ns, index))
    }

    /// The thread as the bounded start of its opened file tells it.
    fn rollout_thread(
        file: &fs::File,
        rel_path: &str,
        file_size: u64,
        mtime_ns: Option<i64>,
        index: &HashMap<String, (String, Option<String>)>,
    ) -> Option<MigrationThread> {
        let file_mtime =
            super::file_mtime_ms(file).or_else(|| mtime_ns.and_then(super::checked_mtime_ns_to_ms));
        let mut reader = BufReader::new(Read::take(file, MAX_HEADER_BYTES as u64));
        let mut line_buf = Vec::new();
        let mut session_id: Option<String> = None;
        let mut cwd: Option<(String, String)> = None;
        let mut model: Option<String> = None;
        let mut created_at: Option<String> = None;
        let mut updated_at: Option<String> = None;
        let mut first_user: Option<String> = None;
        let (mut resp_count, mut legacy_count, mut event_count) = (0u32, 0u32, 0u32);
        let mut saw_valid_json = false;

        let mut note_user = |text: &str| {
            if first_user.is_none() && !text.trim().is_empty() {
                let scrubbed = scrub_title(text);
                let snippet = clip_clean(&scrubbed, MAX_TITLE_BYTES);
                if !snippet.is_empty() {
                    first_user = Some(snippet);
                }
            }
        };

        while let Ok(Some(oversized)) =
            read_bounded_line(&mut reader, &mut line_buf, MAX_HEADER_BYTES)
        {
            if oversized || line_buf.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if !value.is_object() {
                continue;
            }
            saw_valid_json = true;
            if let Some(ts) = non_empty_str(value.get("timestamp")) {
                if created_at.is_none() {
                    created_at = Some(ts.to_owned());
                }
                updated_at = Some(ts.to_owned());
            }
            let payload = value.get("payload").unwrap_or(&Value::Null);
            match value.get("type").and_then(Value::as_str) {
                Some("session_meta") => {
                    if session_id.is_none() {
                        session_id = non_empty_str(payload.get("id")).map(str::to_owned);
                    }
                    if cwd.is_none() {
                        cwd = named_folder(payload.get("cwd"));
                    }
                    if model.is_none() {
                        model = non_empty_str(payload.get("model")).map(str::to_owned);
                    }
                    if created_at.is_none() {
                        created_at = non_empty_str(payload.get("timestamp")).map(str::to_owned);
                    }
                }
                Some("turn_context") => {
                    if cwd.is_none() {
                        cwd = named_folder(payload.get("cwd"));
                    }
                    if model.is_none() {
                        model = non_empty_str(payload.get("model")).map(str::to_owned);
                    }
                }
                Some("response_item") => {
                    if payload.get("type").and_then(Value::as_str) == Some("message")
                        && let Some(role) = role_str(payload)
                    {
                        let body = text_of(payload.get("content"));
                        if !body.trim().is_empty() {
                            resp_count = resp_count.saturating_add(1);
                            if role == "user" {
                                note_user(&body);
                            }
                        }
                    }
                }
                Some("event_msg") => match payload.get("type").and_then(Value::as_str) {
                    Some("user_message") => {
                        let body = payload.get("message").and_then(Value::as_str).unwrap_or("");
                        if !body.trim().is_empty() {
                            event_count = event_count.saturating_add(1);
                            note_user(body);
                        }
                    }
                    Some("agent_message") => {
                        let body = payload.get("message").and_then(Value::as_str).unwrap_or("");
                        if !body.trim().is_empty() {
                            event_count = event_count.saturating_add(1);
                        }
                    }
                    _ => {}
                },
                None | Some("message") => {
                    if let Some(role) = role_str(&value) {
                        let body = text_of(value.get("content"));
                        if !body.trim().is_empty() {
                            legacy_count = legacy_count.saturating_add(1);
                            if role == "user" {
                                note_user(&body);
                            }
                        }
                    }
                }
                Some(_) => {}
            }
        }

        if !saw_valid_json {
            return None;
        }
        let mut message_count = [resp_count, legacy_count, event_count]
            .into_iter()
            .find(|&n| n > 0)
            .unwrap_or(0);
        if message_count == 0 {
            if file_size > MAX_HEADER_BYTES as u64 && (session_id.is_some() || cwd.is_some()) {
                message_count = 1;
            } else {
                return None;
            }
        }

        let (folder, cwd) = cwd.unzip();
        let stem = file_stem_of(rel_path);
        let thread_id = session_id.clone().unwrap_or_else(|| stem.clone());
        let indexed = session_id
            .as_deref()
            .and_then(|id| index.get(id))
            .or_else(|| index.get(&stem));
        let header_ms = updated_at
            .as_deref()
            .and_then(super::parse_timestamp_ms)
            .or_else(|| created_at.as_deref().and_then(super::parse_timestamp_ms));
        let indexed_ms = indexed
            .and_then(|(_, ts)| ts.as_deref())
            .and_then(super::parse_timestamp_ms);
        let updated_at = super::latest_timestamp_rfc3339([header_ms, indexed_ms, file_mtime]);
        let title = indexed
            .map(|(t, _)| t.clone())
            .or(first_user)
            .unwrap_or(stem);
        let detail = match (&model, &cwd) {
            (Some(m), Some(c)) => format!("codex · {m} · {c}"),
            (Some(m), None) => format!("codex · {m}"),
            (None, Some(c)) => format!("codex · {c}"),
            (None, None) => "codex".into(),
        };

        Some(MigrationThread {
            source_path: format!("thread:{rel_path}"),
            thread_id,
            title,
            project_key: None,
            workspace_root: cwd,
            provider: Some("codex".into()),
            model,
            native_session_id: session_id,
            message_count,
            created_at,
            updated_at,
            detail: clip_clean(&detail, MAX_DETAIL_BYTES),
            outline: TreeOutline::default(),
            folder,
        })
    }

    pub(super) fn load_threads_turns(
        root: &Path,
        is_dir: bool,
        thread_source_paths: &[String],
        max_messages_per_thread: usize,
    ) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
        let mut out = BTreeMap::new();
        if !is_dir {
            let (parent, name) = split(root)?;
            let dir = Dir::open(parent)?;
            for requested in thread_source_paths {
                if thread_key(requested)? == name {
                    let file = dir.open_file(name)?;
                    out.insert(
                        requested.clone(),
                        load_session(file, name, max_messages_per_thread)?,
                    );
                }
            }
            return Ok(out);
        }

        let dir = Dir::open(root)?;
        for requested in thread_source_paths {
            let rel = thread_key(requested)?;
            if let Ok(file) = dir.open_relative_file(rel) {
                out.insert(
                    requested.clone(),
                    load_session(file, rel, max_messages_per_thread)?,
                );
            }
        }
        Ok(out)
    }

    /// Header and turns of one opened file, so that the folder belongs to the turns.
    fn load_session(
        mut file: fs::File,
        rel_path: &str,
        max_messages_per_thread: usize,
    ) -> Result<LoadedThreadTurns, Rejection> {
        let size = file.metadata().map_err(|_| invalid())?.len();
        let session =
            rollout_thread(&file, rel_path, size, None, &HashMap::new()).map(SessionHeader::from);
        file.rewind().map_err(|_| invalid())?;
        Ok(LoadedThreadTurns {
            session,
            ..stream_turns(file, max_messages_per_thread)?
        })
    }

    fn stream_turns(
        file: fs::File,
        max_messages_per_thread: usize,
    ) -> Result<LoadedThreadTurns, Rejection> {
        let (mut reader, sought) = tail_jsonl_reader(file)?;
        let mut line_buf = Vec::new();
        let cap = max_messages_per_thread.min(1024);
        let mut responses = VecDeque::with_capacity(cap);
        let mut legacy = VecDeque::with_capacity(cap);
        let mut events = VecDeque::with_capacity(cap);
        let (mut total_resp, mut total_legacy, mut total_events) = (0usize, 0usize, 0usize);

        while let Some(oversized) =
            read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES)
                .map_err(|_| invalid())?
        {
            if oversized || line_buf.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if !value.is_object() {
                continue;
            }
            let created_at = non_empty_str(value.get("timestamp")).map(str::to_owned);
            let payload = value.get("payload").unwrap_or(&Value::Null);
            match value.get("type").and_then(Value::as_str) {
                Some("response_item") => {
                    if payload.get("type").and_then(Value::as_str) == Some("message")
                        && let Some(role) = role_str(payload)
                    {
                        push_raw_ring(
                            &mut responses,
                            &mut total_resp,
                            max_messages_per_thread,
                            role,
                            text_of(payload.get("content")),
                            created_at,
                        );
                    }
                }
                Some("event_msg") => {
                    if let Some(kind @ ("user_message" | "agent_message")) =
                        payload.get("type").and_then(Value::as_str)
                    {
                        let role = if kind == "agent_message" {
                            "assistant"
                        } else {
                            "user"
                        };
                        let msg = payload.get("message").and_then(Value::as_str).unwrap_or("");
                        push_raw_ring(
                            &mut events,
                            &mut total_events,
                            max_messages_per_thread,
                            role,
                            msg.to_owned(),
                            created_at,
                        );
                    }
                }
                None | Some("message") => {
                    if let Some(role) = role_str(&value) {
                        push_raw_ring(
                            &mut legacy,
                            &mut total_legacy,
                            max_messages_per_thread,
                            role,
                            text_of(value.get("content")),
                            created_at,
                        );
                    }
                }
                Some(_) => {}
            }
        }

        let (chosen, total) = [
            (responses, total_resp),
            (legacy, total_legacy),
            (events, total_events),
        ]
        .into_iter()
        .find(|(_, total)| *total > 0)
        .unwrap_or_else(|| (VecDeque::new(), 0));
        let truncated_earlier = total
            .saturating_sub(chosen.len())
            .saturating_add(usize::from(sought));
        let turns = chosen
            .into_iter()
            .filter_map(|raw| scrubbed_turn(raw.role, &raw.text, raw.created_at))
            .collect();
        Ok(LoadedThreadTurns {
            turns,
            truncated_earlier,
            tree: None,
            notices: Vec::new(),
            session: None,
        })
    }

    type Servers = BTreeMap<String, Value>;

    /// Bounded `[mcp_servers.<name>]` reader keeping only allowlisted fields (no env/headers/tokens).
    #[cfg(test)]
    pub(super) fn toml_mcp_servers(text: &str) -> Servers {
        parse_config_toml(text).0
    }

    pub(super) fn parse_config_toml(text: &str) -> (Servers, MigrationPreferences) {
        let mut servers = Servers::new();
        let mut prefs = MigrationPreferences::default();
        let mut in_section = false;
        let mut current: Option<String> = None;
        let mut pending = String::new();
        for line in text.lines() {
            let line = strip_comment(line);
            let line = line.trim();
            if !pending.is_empty() {
                pending.push(' ');
                pending.push_str(line);
                if !balanced(&pending) {
                    continue;
                }
                let assignment = std::mem::take(&mut pending);
                assign(&mut servers, current.as_deref(), &assignment);
                continue;
            }
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                in_section = true;
                current = table(line)
                    .filter(|keys| keys.len() == 2 && keys[0] == "mcp_servers")
                    .map(|keys| {
                        servers
                            .entry(keys[1].clone())
                            .or_insert_with(|| Value::Object(Map::new()));
                        keys[1].clone()
                    });
                continue;
            }
            if !in_section {
                assign_top_level_pref(&mut prefs, line);
                continue;
            }
            if current.is_some() && !balanced(line) {
                pending = line.to_owned();
                continue;
            }
            assign(&mut servers, current.as_deref(), line);
        }
        if prefs.default_model.is_some() || prefs.default_effort.is_some() {
            prefs.default_provider = Some("codex".into());
        }
        (servers, prefs)
    }

    fn assign_top_level_pref(prefs: &mut MigrationPreferences, line: &str) {
        let Some((key, value)) = line.split_once('=') else {
            return;
        };
        let Some(keys) = key_path(key.trim()) else {
            return;
        };
        let [key] = keys.as_slice() else {
            return;
        };
        if let Some(Value::String(val)) = toml_value(value.trim()) {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return;
            }
            match key.as_str() {
                "model" => prefs.default_model = Some(trimmed.to_owned()),
                "model_reasoning_effort" | "reasoning_effort" | "effort" => {
                    prefs.default_effort = Some(trimmed.to_owned());
                }
                _ => {}
            }
        }
    }

    fn assign(servers: &mut Servers, current: Option<&str>, line: &str) {
        let Some(server) = current else {
            return;
        };
        let Some((key, value)) = line.split_once('=') else {
            return;
        };
        let Some(keys) = key_path(key.trim()) else {
            return;
        };
        let [key] = keys.as_slice() else {
            return;
        };
        if key == "enabled" {
            let trimmed = value.trim();
            if let (Some(flag), Some(Value::Object(def))) = (
                match trimmed {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                },
                servers.get_mut(server),
            ) {
                def.insert(key.clone(), Value::Bool(flag));
            }
            return;
        }
        if !MCP_FIELDS.contains(&key.as_str()) {
            return;
        }
        if let (Some(value), Some(Value::Object(def))) =
            (toml_value(value.trim()), servers.get_mut(server))
        {
            def.insert(key.clone(), value);
        }
    }

    fn table(line: &str) -> Option<Vec<String>> {
        if line.starts_with("[[") {
            return None;
        }
        key_path(line.strip_prefix('[')?.strip_suffix(']')?.trim())
    }

    fn key_path(raw: &str) -> Option<Vec<String>> {
        let mut keys = Vec::new();
        let mut rest = raw.trim();
        loop {
            let (key, after) = if let Some(quoted) = rest.strip_prefix('"') {
                let end = closing_quote(quoted, '"')?;
                (
                    serde_json::from_str::<String>(&rest[..end + 2]).ok()?,
                    &quoted[end + 1..],
                )
            } else if let Some(quoted) = rest.strip_prefix('\'') {
                let end = quoted.find('\'')?;
                (quoted[..end].to_owned(), &quoted[end + 1..])
            } else {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(rest.len());
                if end == 0 {
                    return None;
                }
                (rest[..end].to_owned(), &rest[end..])
            };
            keys.push(key);
            let after = after.trim_start();
            if after.is_empty() {
                return Some(keys);
            }
            rest = after.strip_prefix('.')?.trim_start();
        }
    }

    fn closing_quote(body: &str, quote: char) -> Option<usize> {
        let mut escaped = false;
        for (index, c) in body.char_indices() {
            match c {
                '\\' if !escaped => escaped = true,
                c if c == quote && !escaped => return Some(index),
                _ => escaped = false,
            }
        }
        None
    }

    fn toml_value(raw: &str) -> Option<Value> {
        if let Some(body) = raw.strip_prefix('[') {
            let body = body.trim_end().strip_suffix(']')?;
            let mut items = Vec::new();
            let mut rest = body.trim();
            while !rest.is_empty() {
                let (item, after) = toml_string(rest)?;
                items.push(Value::from(item));
                rest = after.trim_start();
                rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
            }
            return Some(Value::Array(items));
        }
        let (text, after) = toml_string(raw)?;
        after.trim().is_empty().then(|| Value::from(text))
    }

    fn toml_string(raw: &str) -> Option<(String, &str)> {
        if let Some(body) = raw.strip_prefix('"') {
            let end = closing_quote(body, '"')?;
            let text = serde_json::from_str::<String>(&raw[..end + 2]).ok()?;
            Some((text, &body[end + 1..]))
        } else {
            let body = raw.strip_prefix('\'')?;
            let end = body.find('\'')?;
            Some((body[..end].to_owned(), &body[end + 1..]))
        }
    }

    fn strip_comment(line: &str) -> &str {
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for (index, c) in line.char_indices() {
            match (quote, c) {
                (Some('"'), '\\') if !escaped => {
                    escaped = true;
                    continue;
                }
                (Some(q), c) if c == q && !escaped => quote = None,
                (None, '"' | '\'') => quote = Some(c),
                (None, '#') => return &line[..index],
                _ => {}
            }
            escaped = false;
        }
        line
    }

    fn balanced(text: &str) -> bool {
        let mut depth = 0i64;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for c in text.chars() {
            match (quote, c) {
                (Some('"'), '\\') if !escaped => {
                    escaped = true;
                    continue;
                }
                (Some(q), c) if c == q && !escaped => quote = None,
                (None, '"' | '\'') => quote = Some(c),
                (None, '[') => depth += 1,
                (None, ']') => depth -= 1,
                _ => {}
            }
            escaped = false;
        }
        depth <= 0
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use akort_daemon_kernel::test_support::TempDir;

    use super::super::t3::tests::t3_db;
    use super::*;

    #[test]
    fn the_denylist_matches_every_credential_shape_case_insensitively() {
        for name in [
            "secrets",
            "SECRETS",
            ".credentials.json",
            "Auth.JSON",
            ".env",
            ".env.local",
            ".ENV.production",
            "private.key",
            "cert.PEM",
        ] {
            assert!(is_denylisted_name(name), "{name}");
        }
        for name in [
            "session.jsonl",
            "env",
            ".envrc",
            "keys.json",
            "pem",
            "settings.json",
        ] {
            assert!(!is_denylisted_name(name), "{name}");
        }
        assert!(is_denylisted_path(Path::new("/a/Secrets/b.jsonl")));
        assert!(!is_denylisted_path(Path::new("/a/secret/b.jsonl")));
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_walk_never_opens_a_denylisted_file_or_directory() {
        let state = TempDir::new("snap-deny-state");
        let source = TempDir::new("snap-deny-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let project = root.join("projects/p");
        fs::create_dir_all(project.join("secrets")).unwrap();
        fs::create_dir_all(root.join("sessions/secrets")).unwrap();
        let line = "{\"role\":\"user\",\"content\":\"hello\"}\n";
        fs::write(project.join("ok.jsonl"), line).unwrap();
        fs::write(root.join("sessions/ok.jsonl"), line).unwrap();
        let mut denied = vec![project.join("secrets"), root.join("sessions/secrets")];
        for name in [
            ".credentials.json",
            "auth.json",
            "a.key",
            "a.pem",
            ".env",
            ".env.local",
            ".env.x.jsonl",
        ] {
            for dir in [&root, &project, &root.join("sessions")] {
                fs::write(dir.join(name), line).unwrap();
                denied.push(dir.join(name));
            }
        }
        for kind in [SourceKind::ClaudeCode, SourceKind::Codex] {
            let scanned = scan(kind, root.to_str().unwrap(), &state.0).expect("scan");
            assert!(scanned.items.iter().any(|item| !item.skipped));
        }
        let opened = super::super::source::hooks::opened_paths();
        assert!(
            opened.iter().any(|path| path.starts_with(&root)),
            "the hook sees opens"
        );
        for path in &denied {
            assert!(!opened.contains(path), "{} was opened", path.display());
        }
        for path in [root.join("auth.json"), project.join("secrets/x.jsonl")] {
            assert!(scan(SourceKind::Codex, path.to_str().unwrap(), &state.0).is_err());
            assert!(!super::super::source::hooks::opened_paths().contains(&path));
        }
    }

    #[test]
    fn codex_toml_keeps_only_allowlisted_mcp_fields() {
        let servers = codex::toml_mcp_servers(concat!(
            "[mcp_servers.a]\n",
            "command = \"run\" # comment\n",
            "args = [\n  \"--x\",\n  \"y # not a comment\",\n]\n",
            "env = { T = \"secret\" }\n",
            "bearer_token_env_var = \"T\"\n",
            "[mcp_servers.a.env]\n",
            "T = \"secret\"\n",
            "[mcp_servers.'b']\n",
            "url = 'https://b'\n",
        ));
        assert_eq!(
            servers.get("a"),
            Some(&serde_json::json!({"command": "run", "args": ["--x", "y # not a comment"]}))
        );
        assert_eq!(
            servers.get("b"),
            Some(&serde_json::json!({"url": "https://b"}))
        );
        assert_eq!(servers.len(), 2);
    }

    fn claude_line(text: &str) -> String {
        format!("{}\n", serde_json::json!({"role": "user", "content": text}))
    }

    #[cfg(unix)]
    #[test]
    fn preview_reads_bounded_headers_and_caps_claude_sessions() {
        let state = TempDir::new("snap-cap-state");
        let source = TempDir::new("snap-cap-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let proj = root.join("projects/p");
        fs::create_dir_all(&proj).unwrap();
        for n in 0..(MAX_PREVIEW_CLAUDE_SESSIONS + 5) {
            fs::write(proj.join(format!("s{n:03}.jsonl")), claude_line("hello")).unwrap();
        }
        let scanned = scan(SourceKind::ClaudeCode, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.expect("migration plan");
        assert_eq!(plan.threads.len(), MAX_PREVIEW_CLAUDE_SESSIONS);
        assert!(
            plan.threads
                .iter()
                .all(|t| t.source_path.starts_with("thread:projects/p/"))
        );
    }

    #[test]
    fn the_walk_entry_budget_is_cumulative_across_directories() {
        let state = TempDir::new("snap-entries-state");
        let source = TempDir::new("snap-entries-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let dir_a = root.join("sessions/a");
        let dir_b = root.join("sessions/b");
        let dir_c = root.join("sessions/c");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::create_dir_all(&dir_c).unwrap();
        fs::write(dir_a.join("ok.jsonl"), claude_line("before budget")).unwrap();
        fs::write(dir_c.join("late.jsonl"), claude_line("past budget")).unwrap();
        for dir in [&dir_a, &dir_b] {
            for n in 0..(MAX_ENTRIES / 2 + 1) {
                fs::write(dir.join(format!("f{n}")), "").unwrap();
            }
        }
        let mut budget = MAX_ENTRIES;
        let (plan, _) = codex::scan(&root, true, &mut budget).expect("soft-cap scan succeeds");
        assert_eq!(budget, 0, "cumulative budget stops once exhausted");
        assert!(
            plan.threads
                .iter()
                .any(|t| t.source_path == "thread:sessions/a/ok.jsonl"),
            "entries before the budget cutoff are preserved"
        );
        assert!(
            !plan
                .threads
                .iter()
                .any(|t| t.source_path.contains("sessions/c/")),
            "walk must stop without descending into directories past the budget"
        );
        let scanned = scan(SourceKind::Codex, root.to_str().unwrap(), &state.0)
            .expect("top-level preview succeeds under soft-cap walk");
        assert!(scanned.items.iter().any(|i| !i.skipped));
    }

    #[test]
    fn commit_turn_loader_bounds_and_scrubs_messages_per_thread() {
        let state = TempDir::new("snap-turns-state");
        let source = TempDir::new("snap-turns-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let mut content = String::new();
        for n in 0..20 {
            content.push_str(&claude_line(&format!(
                "msg-{n} token=sk-ant-api03-secretvalue1234567890"
            )));
        }
        content.push_str("{\"role\":\"user\",\"content\":\"half-written live line");
        fs::write(root.join("a.jsonl"), content).unwrap();
        let scanned = scan(SourceKind::ClaudeCode, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.unwrap();
        assert_eq!(plan.threads.len(), 1);
        let loaded = load_snapshot_threads_turns(
            SourceKind::ClaudeCode,
            &root,
            &state.0,
            std::slice::from_ref(&plan.threads[0].source_path),
            5,
        )
        .unwrap();
        let turns = &loaded[&plan.threads[0].source_path];
        assert_eq!(turns.truncated_earlier, 15);
        assert_eq!(turns.turns.len(), 5);
        assert!(turns.turns[0].text.contains("msg-15"));
        assert!(turns.turns[4].text.contains("msg-19"));
        assert!(
            turns
                .turns
                .iter()
                .all(|t| !t.text.contains("secretvalue") && t.text.contains(REDACTED))
        );
    }

    #[test]
    fn a_selected_path_without_the_thread_prefix_is_refused() {
        let state = TempDir::new("snap-prefix-state");
        let source = TempDir::new("snap-prefix-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let file = root.join("s.jsonl");
        fs::write(&file, claude_line("hello")).unwrap();
        t3_db(
            &root.join(T3_DB),
            "CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT);
             INSERT INTO projection_thread_messages VALUES ('m', 's', 'user', 'hello', '1');",
        );
        for (kind, path, id) in [
            (SourceKind::ClaudeCode, &root, "s.jsonl"),
            (SourceKind::ClaudeCode, &file, "s.jsonl"),
            (SourceKind::Codex, &root, "s.jsonl"),
            (SourceKind::Codex, &file, "s.jsonl"),
            (SourceKind::T3Code, &root, "s"),
        ] {
            let load = |selected: String| {
                let raw = path.to_str().unwrap();
                scan_and_load_snapshot(kind, raw, &state.0, &[selected], 5)
            };
            let good = format!("thread:{id}");
            let (_, loaded) = load(good.clone()).expect("the current form loads");
            assert_eq!(loaded[&good].turns[0].text, "hello", "{kind:?}");
            for old in ["s".to_owned(), id.to_owned(), format!("/db#thread:{id}")] {
                assert!(load(old.clone()).is_err(), "{kind:?} {old}");
            }
        }
        let (_, loaded) = scan_and_load_snapshot(
            SourceKind::ClaudeCode,
            file.to_str().unwrap(),
            &state.0,
            &["thread:s".into()],
            5,
        )
        .unwrap();
        assert!(loaded.is_empty(), "a bare stem names no file");
    }

    #[test]
    fn source_paths_past_the_row_budget_become_bounded_skipped_markers() {
        let long = format!("thread:/x/{}", "é".repeat(1_000));
        let clipped = bounded(&long, "#skipped:path_too_long");
        assert!(clipped.len() <= MAX_ITEM_SOURCE_PATH_BYTES);
        assert!(clipped.ends_with("#skipped:path_too_long"));
        let plan = MigrationPlan {
            flavor: SourceKind::Codex,
            projects: Vec::new(),
            threads: vec![MigrationThread {
                source_path: long,
                thread_id: "t".into(),
                title: "t".into(),
                project_key: None,
                workspace_root: None,
                provider: None,
                model: None,
                native_session_id: None,
                message_count: 1,
                created_at: None,
                updated_at: None,
                detail: String::new(),
                outline: TreeOutline::default(),
                folder: None,
            }],
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
            markers: Vec::new(),
            folders: Vec::new(),
        };
        let (_, items, _) = finalize_plan("/root", plan, "v");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].source_path, clipped);
        assert!(items[0].skipped);
    }

    #[test]
    fn markers_become_titled_skipped_items_after_the_item_limit() {
        let mcp_servers = (0..=MAX_IMPORT_ITEMS)
            .map(|n| MigrationMcpServer {
                source_path: format!("mcp:s{n}"),
                server_key: format!("s{n}"),
                transport: MigrationMcpTransport::Http { url: "x".into() },
                enabled_in_source: true,
                detail: String::new(),
            })
            .collect();
        let plan = MigrationPlan {
            flavor: SourceKind::T3Code,
            projects: Vec::new(),
            threads: Vec::new(),
            mcp_servers,
            preferences: None,
            item_meta: BTreeMap::new(),
            markers: vec![SkippedMarker {
                source_path: "notice:fork".into(),
                item_kind: "notice",
                title: "Plan could not be read".into(),
            }],
            folders: Vec::new(),
        };
        let (plan, items, _) = finalize_plan("/root", plan, "v");
        assert_eq!(items.len(), MAX_IMPORT_ITEMS + 2);
        let last = items.last().unwrap();
        assert_eq!(
            (last.source_path.as_str(), last.skipped),
            ("notice:fork", true)
        );
        let meta = &plan.item_meta["notice:fork"];
        assert_eq!(meta.item_kind, "notice");
        assert_eq!(meta.title, "Plan could not be read");
    }

    #[cfg(unix)]
    #[test]
    fn claude_reads_sibling_dot_claude_json_skips_symlinks_and_streams_large_jsonl() {
        let state = TempDir::new("snap-claude-state");
        let home = TempDir::new("snap-claude-home");
        let home_canon = fs::canonicalize(&home.0).unwrap();
        let claude_dir = home_canon.join(".claude");
        fs::create_dir_all(claude_dir.join("projects/p1/subagents")).unwrap();
        // Symlinks inside ~/.claude must be skipped cleanly rather than failing the scan.
        std::os::unix::fs::symlink("/nonexistent/target", claude_dir.join("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/mcp", claude_dir.join("mcp")).unwrap();
        fs::write(
            home_canon.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {
                    "global-mcp": { "command": "node", "args": ["server.js"], "env": { "SECRET_KEY": "nope", "LANG": "en_US.UTF-8" } }
                },
                "projects": {
                    "/projects/demo": {
                        "mcpServers": {
                            "proj-mcp": { "url": "https://proj.example.com/mcp" }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            claude_dir.join("projects/p1/subagents/child.jsonl"),
            claude_line("subagent should be ignored"),
        )
        .unwrap();
        // Build a >4 MiB session file to prove preview + streaming commit handle large JSONL files.
        let mut big = String::new();
        big.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "sessionId": "sess-1",
                "cwd": "/projects/demo",
                "timestamp": "2026-05-01T10:00:00Z",
                "message": { "role": "user", "content": "First user prompt" }
            })
        ));
        let pad = "x".repeat(40_000);
        for i in 0..120 {
            big.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "sessionId": "sess-1",
                    "message": { "role": "assistant", "content": format!("reply-{i} {pad}") }
                })
            ));
        }
        big.push_str("{\"truncated\": true");
        let session_file = claude_dir.join("projects/p1/sess-1.jsonl");
        fs::write(&session_file, &big).unwrap();
        assert!(session_file.metadata().unwrap().len() > MAX_RECORD_BYTES as u64);

        let scanned = scan(
            SourceKind::ClaudeCode,
            claude_dir.to_str().unwrap(),
            &state.0,
        )
        .unwrap();
        let plan = scanned.migration.expect("plan");
        assert_eq!(plan.projects.len(), 1);
        assert_eq!(
            plan.projects[0].workspace_root.as_deref(),
            Some("/projects/demo")
        );
        assert_eq!(plan.threads.len(), 1);
        assert_eq!(plan.threads[0].title, "First user prompt");
        assert_eq!(plan.threads[0].native_session_id.as_deref(), Some("sess-1"));
        assert_eq!(plan.mcp_servers.len(), 2);

        let loaded = load_snapshot_threads_turns(
            SourceKind::ClaudeCode,
            &claude_dir,
            &state.0,
            std::slice::from_ref(&plan.threads[0].source_path),
            3,
        )
        .unwrap();
        let turns = &loaded[&plan.threads[0].source_path];
        assert_eq!(turns.turns.len(), 3);
        assert_eq!(turns.truncated_earlier, 118);
        assert!(turns.turns[2].text.starts_with("reply-119"));
    }

    #[cfg(unix)]
    #[test]
    fn codex_parses_quoted_toml_keys_session_index_and_streams_large_rollout() {
        let state = TempDir::new("snap-codex-state");
        let source = TempDir::new("snap-codex-src");
        let root = fs::canonicalize(&source.0).unwrap();
        fs::create_dir_all(root.join("sessions/2026/05")).unwrap();
        fs::write(root.join("app.lock"), "busy").unwrap();
        std::os::unix::fs::symlink("/nonexistent/link", root.join("sessions/dangling")).unwrap();
        fs::write(
            root.join("config.toml"),
            concat!(
                "model = \"gpt-5.4\"\n",
                "model_reasoning_effort = \"xhigh\"\n",
                "[mcp_servers.\"stripe\"]\n",
                "url = \"https://mcp.stripe.com\"\n",
                "bearer_token_env_var = \"STRIPE_KEY\"\n",
                "[mcp_servers.\"hypr-computer\"]\n",
                "command = \"hypr-mcp\"\n",
                "args = [\"--serve\"]\n",
                "[mcp_servers.figma]\n",
                "url = \"https://mcp.figma.com\"\n",
                "enabled = false\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("session_index.jsonl"),
            "{\"id\":\"codex-sess-1\",\"thread_name\":\"Refactor parser\",\"updated_at\":\"2026-05-02T12:00:00Z\"}\n",
        )
        .unwrap();

        let mut rollout = String::new();
        rollout.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "type": "session_meta",
                "timestamp": "2026-05-01T00:00:00Z",
                "payload": { "id": "codex-sess-1", "cwd": "/projects/akort" }
            })
        ));
        let pad = "y".repeat(40_000);
        for i in 0..120 {
            rollout.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "timestamp": "2026-05-01T00:01:00Z",
                    "payload": {
                        "type": "message",
                        "role": if i % 2 == 0 { "user" } else { "assistant" },
                        "content": [{ "type": "input_text", "text": format!("turn-{i} {pad}") }]
                    }
                })
            ));
            rollout.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": format!("dup-{i}") }
                })
            ));
        }
        rollout.push_str("{\"type\":\"response_item\",\"payload\":{");
        let rollout_path = root.join("sessions/2026/05/rollout-1.jsonl");
        fs::write(&rollout_path, &rollout).unwrap();
        assert!(rollout_path.metadata().unwrap().len() > MAX_RECORD_BYTES as u64);

        let scanned = scan(SourceKind::Codex, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.expect("plan");
        let prefs = plan.preferences.expect("prefs");
        assert_eq!(prefs.default_provider.as_deref(), Some("codex"));
        assert_eq!(prefs.default_model.as_deref(), Some("gpt-5.4"));
        assert_eq!(prefs.default_effort.as_deref(), Some("xhigh"));

        let mcp_names: Vec<&str> = plan
            .mcp_servers
            .iter()
            .map(|s| s.server_key.as_str())
            .collect();
        assert!(mcp_names.contains(&"stripe"));
        assert!(mcp_names.contains(&"hypr-computer"));
        assert!(mcp_names.contains(&"figma"));
        let figma = plan
            .mcp_servers
            .iter()
            .find(|s| s.server_key == "figma")
            .unwrap();
        assert!(!figma.enabled_in_source);

        assert_eq!(plan.projects.len(), 1);
        assert_eq!(plan.threads.len(), 1);
        assert_eq!(plan.threads[0].title, "Refactor parser");
        assert_eq!(
            plan.threads[0].native_session_id.as_deref(),
            Some("codex-sess-1")
        );

        let loaded = load_snapshot_threads_turns(
            SourceKind::Codex,
            &root,
            &state.0,
            std::slice::from_ref(&plan.threads[0].source_path),
            4,
        )
        .unwrap();
        let turns = &loaded[&plan.threads[0].source_path];
        assert_eq!(turns.turns.len(), 4);
        assert_eq!(turns.truncated_earlier, 116);
        assert!(turns.turns[0].text.starts_with("turn-116"));
        assert!(turns.turns[3].text.starts_with("turn-119"));
    }

    #[test]
    fn unparseable_yaml_secret_in_title_redacts_fail_closed_and_http_mcp_detail_strips_query_and_fragment()
     {
        let state = TempDir::new("snap-p1-2-state");
        let source = TempDir::new("snap-p1-2-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let yaml_title = "Deploy config:\npassword: |\n  yaml-block-secret-999";

        let claude_root = root.join("claude");
        fs::create_dir_all(&claude_root).unwrap();
        fs::write(claude_root.join("s1.jsonl"), claude_line(yaml_title)).unwrap();
        fs::write(
            claude_root.join("settings.json"),
            serde_json::json!({
                "mcpServers": {
                    "leaky": {
                        "url": "https://alice:pw123@mcp.example.com/rpc?api_key=opaque123#frag"
                    },
                    "opaque": {
                        "url": "https://mcp.example.com/v2?k=opaque456#sec"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let claude_scan = scan(
            SourceKind::ClaudeCode,
            claude_root.to_str().unwrap(),
            &state.0,
        )
        .unwrap();
        let claude_plan = claude_scan.migration.expect("claude plan");
        assert_eq!(claude_plan.threads[0].title, "[Redacted title]");
        assert!(
            !claude_plan.threads[0]
                .title
                .contains("yaml-block-secret-999"),
            "YAML block scalar secret must never leak into preview title"
        );
        for (key, expected_detail, forbidden_list) in [
            (
                "leaky",
                "http · https://mcp.example.com/rpc",
                &["alice", "pw123", "opaque123", "api_key", "#frag", "?"][..],
            ),
            (
                "opaque",
                "http · https://mcp.example.com/v2",
                &["opaque456", "#sec", "?"][..],
            ),
        ] {
            let srv = claude_plan
                .mcp_servers
                .iter()
                .find(|s| s.server_key == key)
                .unwrap();
            assert_eq!(srv.detail, expected_detail);
            for forbidden in forbidden_list {
                assert!(
                    !srv.detail.contains(forbidden),
                    "{forbidden:?} leaked into MCP detail: {}",
                    srv.detail
                );
            }
            let meta = &claude_plan.item_meta[&format!("mcp:{key}")];
            assert_eq!(meta.detail, expected_detail);
            match &srv.transport {
                MigrationMcpTransport::Http { url } => {
                    assert!(
                        akort_daemon_authz::mcp_config::validate_transport(
                            &akort_daemon_authz::mcp_config::ExternalMcpTransport::StreamableHttp {
                                url: url.clone(),
                                headers: BTreeMap::new(),
                            },
                        )
                        .is_err(),
                        "validate_transport must still reject unsafe URL at commit: {url}"
                    );
                }
                other => panic!("expected http transport, got {other:?}"),
            }
        }

        let codex_root = root.join("codex");
        fs::create_dir_all(&codex_root).unwrap();
        fs::write(
            codex_root.join("session_index.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"id": "c1", "thread_name": yaml_title})
            ),
        )
        .unwrap();
        fs::write(
            codex_root.join("c1.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({"type": "session_meta", "payload": {"id": "c1"}}),
                serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": yaml_title}})
            ),
        )
        .unwrap();
        let codex_scan = scan(SourceKind::Codex, codex_root.to_str().unwrap(), &state.0).unwrap();
        assert_eq!(
            codex_scan.migration.unwrap().threads[0].title,
            "[Redacted title]"
        );

        let t3_root = root.join("t3");
        fs::create_dir_all(&t3_root).unwrap();
        t3_db(
            &t3_root.join(T3_DB),
            &format!(
                "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, title TEXT);
                 CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT);
                 INSERT INTO projection_threads VALUES ('t1', '{}');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hello', '1');",
                yaml_title.replace('\'', "''")
            ),
        );
        let t3_scan = scan(SourceKind::T3Code, t3_root.to_str().unwrap(), &state.0).unwrap();
        assert_eq!(
            t3_scan.migration.unwrap().threads[0].title,
            "[Redacted title]"
        );
    }

    #[test]
    fn jsonl_stream_turns_seeks_last_16_mib_and_marks_truncated() {
        let state = TempDir::new("snap-tail-state");
        let source = TempDir::new("snap-tail-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let claude_path = root.join("huge-claude.jsonl");
        {
            let mut f = fs::File::create(&claude_path).unwrap();
            let filler = claude_line(&"a".repeat(64 * 1024));
            let mut written = 0u64;
            while written <= MAX_JSONL_TAIL_BYTES + 128 * 1024 {
                f.write_all(filler.as_bytes()).unwrap();
                written += filler.len() as u64;
            }
            f.write_all(claude_line("final-claude-turn").as_bytes())
                .unwrap();
        }
        assert!(claude_path.metadata().unwrap().len() > MAX_JSONL_TAIL_BYTES);
        let loaded = load_snapshot_threads_turns(
            SourceKind::ClaudeCode,
            &claude_path,
            &state.0,
            &["thread:huge-claude.jsonl".into()],
            2,
        )
        .unwrap();
        let turns = &loaded["thread:huge-claude.jsonl"];
        assert!(turns.truncated_earlier > 0);
        assert_eq!(
            turns.turns.last().map(|t| t.text.as_str()),
            Some("final-claude-turn")
        );

        let codex_path = root.join("huge-codex.jsonl");
        {
            let mut f = fs::File::create(&codex_path).unwrap();
            let filler = format!(
                "{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "b".repeat(64 * 1024) }]
                    }
                })
            );
            let mut written = 0u64;
            while written <= MAX_JSONL_TAIL_BYTES + 128 * 1024 {
                f.write_all(filler.as_bytes()).unwrap();
                written += filler.len() as u64;
            }
            let last = format!(
                "{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "final-codex-turn" }]
                    }
                })
            );
            f.write_all(last.as_bytes()).unwrap();
        }
        let loaded = load_snapshot_threads_turns(
            SourceKind::Codex,
            &codex_path,
            &state.0,
            &["thread:huge-codex.jsonl".into()],
            2,
        )
        .unwrap();
        let turns = &loaded["thread:huge-codex.jsonl"];
        assert!(turns.truncated_earlier > 0);
        assert_eq!(
            turns.turns.last().map(|t| t.text.as_str()),
            Some("final-codex-turn")
        );
    }
}
