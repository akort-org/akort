// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only, denylist-gated migrators for T3 Code, Claude Code, and Codex CLI.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::source::{
    Fingerprint, MAX_SESSION_TURNS, MAX_TURN_BYTES, Scan, ScannedItem, SourceKind, clip,
    contained_path, content_text, is_sensitive_key_name, rejected, scrub_session_text,
    strip_windows_verbatim,
};
use crate::error::{Rejection, invalid, unsupported};

#[allow(dead_code)]
pub type ImportError = Rejection;

pub(crate) const MAX_IMPORT_ITEMS: usize = 500;
pub(crate) const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;
#[allow(dead_code)]
pub(crate) const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
#[allow(dead_code)]
pub(crate) const MAX_SNAPSHOT_TURNS: usize = MAX_SESSION_TURNS;
pub(crate) const MAX_ITEM_SOURCE_PATH_BYTES: usize = 1536;
const MAX_DEPTH: usize = 32;
const MAX_ENTRIES: usize = 20_000;
const MAX_SNAPSHOT_DB_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IMPORT_THREADS: usize = 250;
const MAX_PREVIEW_CLAUDE_SESSIONS: usize = 150;
const MAX_PREVIEW_CODEX_SESSIONS: usize = 150;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_JSONL_LINE_BYTES: usize = 512 * 1024;
const MAX_JSONL_TAIL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CODEX_INDEX_BYTES: usize = 8 * 1024 * 1024;
const MAX_TITLE_BYTES: usize = 120;
const MAX_DETAIL_BYTES: usize = 160;
const T3_DB: &str = "statev2.sqlite";
const REDACTED: &str = "[redacted]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationProject {
    pub source_path: String,
    pub project_key: String,
    pub title: String,
    pub workspace_root: Option<String>,
    pub default_model: Option<String>,
    pub updated_at: Option<String>,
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
    pub archived: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationMcpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        cwd: Option<String>,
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
    fn is_empty(&self) -> bool {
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
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationTurn {
    pub role: String,
    pub text: String,
    pub fully_scrubbed: bool,
    pub created_at: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedThreadTurns {
    pub turns: Vec<MigrationTurn>,
    pub truncated_earlier: usize,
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
    let (plan, version) = match kind {
        SourceKind::T3Code => t3::scan(&root, meta.is_dir(), state_dir)?,
        SourceKind::ClaudeCode => claude::scan(&root, meta.is_dir(), state_dir, &mut budget)?,
        SourceKind::Codex => codex::scan(&root, meta.is_dir(), &mut budget)?,
        SourceKind::Repo | SourceKind::Dir | SourceKind::Session => return Err(invalid()),
    };
    let (plan, items, digest) = finalize_plan(&path, plan, &version);
    if items.is_empty() {
        return Err(invalid());
    }
    Ok(Scan {
        path,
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
    })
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

/// Commit-time bounded message reader for T3 Code, Claude Code, and Codex CLI snapshots.
#[allow(dead_code)]
pub fn load_snapshot_threads_turns(
    kind: SourceKind,
    source_root: &Path,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, ImportError> {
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
        SourceKind::T3Code => t3::load_threads_turns(
            &root,
            meta.is_dir(),
            state_dir,
            thread_source_paths,
            max_messages_per_thread,
        ),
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
        SourceKind::Repo | SourceKind::Dir | SourceKind::Session => Err(invalid()),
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
                turns: Vec::new(),
            });
            return false;
        }
        item_meta.insert(source_path.clone(), meta);
        items.push(ScannedItem {
            source_path,
            skipped: false,
            turns: Vec::new(),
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
            turns: Vec::new(),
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

fn clip_clean(raw: &str, max_bytes: usize) -> String {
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

fn canonical_or_trimmed_cwd(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = akort_proto::normalize_folder_path(raw);
    let trimmed = Some(trimmed.as_str()).filter(|path| *path != "/")?;
    validate_workspace_root(trimmed)?;
    if let Ok(canon) = fs::canonicalize(trimmed)
        && let Some(s) = canon.to_str()
    {
        return validate_workspace_root(akort_proto::strip_windows_verbatim_drive(s));
    }
    Some(trimmed.to_owned())
}

fn project_key_from_cwd(cwd: &str) -> (String, String) {
    let base = Path::new(cwd)
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(cwd);
    let slug: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "workspace" } else { slug };
    let hash = hex::encode(Sha256::digest(cwd.as_bytes()));
    (format!("{slug}-{}", &hash[..8]), base.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Entry {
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

enum Loaded {
    Bytes(Vec<u8>),
    TooLarge,
}

fn load_bounded(file: fs::File, max_bytes: usize) -> Result<Loaded, Rejection> {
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

    pub(super) struct Dir {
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
        pub(super) fn open(path: &Path) -> Result<Self, Rejection> {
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

        pub(super) fn child(&self, name: &str) -> Result<Self, Rejection> {
            let path = self.path.join(name);
            guard(&path)?;
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd =
                rustix::fs::openat(&self.fd, name, flags, Mode::empty()).map_err(|_| invalid())?;
            Ok(Self { fd, path })
        }

        pub(super) fn open_file(&self, name: &str) -> Result<fs::File, Rejection> {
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

        pub(super) fn open_file_ro(&self, name: &str) -> Result<Option<fs::File>, Rejection> {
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

        pub(super) fn stat(&self, name: &str) -> Option<(Entry, u64)> {
            rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
                .ok()
                .map(|stat| (kind(stat.st_mode), stat.st_size.max(0) as u64))
        }
    }

    pub(super) fn same_file(file: &fs::File, path: &Path) -> bool {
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

    pub(super) struct Dir {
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
        pub(super) fn open(path: &Path) -> Result<Self, Rejection> {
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

        pub(super) fn child(&self, name: &str) -> Result<Self, Rejection> {
            Self::open(&self.path.join(name))
        }

        pub(super) fn open_file(&self, name: &str) -> Result<fs::File, Rejection> {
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

        pub(super) fn open_file_ro(&self, name: &str) -> Result<Option<fs::File>, Rejection> {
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

        pub(super) fn stat(&self, name: &str) -> Option<(Entry, u64)> {
            fs::symlink_metadata(self.path.join(name))
                .ok()
                .map(|meta| (kind(&meta), meta.len()))
        }
    }

    pub(super) fn same_file(file: &fs::File, path: &Path) -> bool {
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

use dir::{Dir, same_file};

fn split(path: &Path) -> Result<(&Path, &str), Rejection> {
    match (
        path.parent(),
        path.file_name().and_then(|name| name.to_str()),
    ) {
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(invalid()),
    }
}

const MCP_FIELDS: [&str; 6] = ["command", "args", "url", "type", "transport", "cwd"];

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

fn scrub_title(raw: &str) -> String {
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

fn parse_mcp_server(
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
                cwd: t
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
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
            cwd: obj
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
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

fn push_mcp_server(out: &mut Vec<MigrationMcpServer>, server: MigrationMcpServer) {
    if !out.iter().any(|s| s.source_path == server.source_path) {
        out.push(server);
    }
}

#[allow(dead_code)]
fn scrubbed_turn(role: &str, text: &str, created_at: Option<String>) -> Option<MigrationTurn> {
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

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn collect_known_workspace_roots<'a>(
    roots: impl IntoIterator<Item = Option<&'a str>>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut known_roots = Vec::new();
    for ws in roots.into_iter().flatten() {
        let candidate = match akort_proto::worktree::resolve_live_linked_worktree(Path::new(ws)) {
            Some(main) => main,
            None if !akort_proto::worktree::is_ephemeral_worktree_path(ws) => ws.to_owned(),
            None => continue,
        };
        if seen.insert(candidate.clone()) {
            known_roots.push(candidate);
        }
    }
    known_roots
}

fn resolve_thread_workspaces(plan: &mut MigrationPlan) {
    let known_roots =
        collect_known_workspace_roots(plan.threads.iter().map(|t| t.workspace_root.as_deref()));
    let mut projects_by_cwd: BTreeMap<String, MigrationProject> = BTreeMap::new();
    for thread in &mut plan.threads {
        let Some(raw_ws) = thread.workspace_root.clone() else {
            thread.project_key = None;
            continue;
        };
        match akort_proto::worktree::resolve_workspace_path(&raw_ws, &known_roots) {
            akort_proto::worktree::ResolvedWorkspace::Canonical(root) => {
                let entry = projects_by_cwd.entry(root.clone()).or_insert_with(|| {
                    let (key, title) = project_key_from_cwd(&root);
                    MigrationProject {
                        source_path: format!("project:{key}"),
                        project_key: key,
                        title,
                        workspace_root: Some(root.clone()),
                        default_model: None,
                        updated_at: None,
                    }
                });
                thread.project_key = Some(entry.project_key.clone());
                thread.workspace_root = Some(root);
            }
            akort_proto::worktree::ResolvedWorkspace::UnresolvedEphemeral => {
                tracing::debug!(
                    cwd = %raw_ws,
                    thread_id = %thread.thread_id,
                    "dropping unresolvable ephemeral worktree workspace root"
                );
                thread.project_key = None;
                thread.workspace_root = None;
            }
        }
    }
    plan.projects = projects_by_cwd.into_values().collect();
}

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
        let file_mtime = super::file_mtime_ms(&file)
            .or_else(|| mtime_ns.and_then(super::checked_mtime_ns_to_ms));
        let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES as u64));
        let mut line_buf = Vec::new();
        let mut session_id: Option<String> = None;
        let mut cwd: Option<String> = None;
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
                cwd = non_empty_str(value.get("cwd")).and_then(canonical_or_trimmed_cwd);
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
            return Ok(None);
        }
        if message_count == 0 {
            if file_size > MAX_HEADER_BYTES as u64 && (session_id.is_some() || cwd.is_some()) {
                message_count = 1;
            } else {
                return Ok(None);
            }
        }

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

        Ok(Some(MigrationThread {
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
            archived: false,
            detail: clip_clean(&detail, MAX_DETAIL_BYTES),
        }))
    }

    #[allow(dead_code)]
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
            let stem = file_stem_of(name);
            for requested in thread_source_paths {
                let key = requested.strip_prefix("thread:").unwrap_or(requested);
                if key == name || key == stem {
                    let file = dir.open_file(name)?;
                    out.insert(
                        requested.clone(),
                        stream_turns(file, max_messages_per_thread)?,
                    );
                }
            }
            return Ok(out);
        }

        let dir = Dir::open(root)?;
        for requested in thread_source_paths {
            let Some(rel) = requested.strip_prefix("thread:") else {
                continue;
            };
            if let Ok(file) = dir.open_relative_file(rel) {
                out.insert(
                    requested.clone(),
                    stream_turns(file, max_messages_per_thread)?,
                );
            }
        }
        Ok(out)
    }

    #[allow(dead_code)]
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
        let file_mtime = super::file_mtime_ms(&file)
            .or_else(|| mtime_ns.and_then(super::checked_mtime_ns_to_ms));
        let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES as u64));
        let mut line_buf = Vec::new();
        let mut session_id: Option<String> = None;
        let mut cwd: Option<String> = None;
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
                        cwd = non_empty_str(payload.get("cwd")).and_then(canonical_or_trimmed_cwd);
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
                        cwd = non_empty_str(payload.get("cwd")).and_then(canonical_or_trimmed_cwd);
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
            return Ok(None);
        }
        let mut message_count = [resp_count, legacy_count, event_count]
            .into_iter()
            .find(|&n| n > 0)
            .unwrap_or(0);
        if message_count == 0 {
            if file_size > MAX_HEADER_BYTES as u64 && (session_id.is_some() || cwd.is_some()) {
                message_count = 1;
            } else {
                return Ok(None);
            }
        }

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

        Ok(Some(MigrationThread {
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
            archived: false,
            detail: clip_clean(&detail, MAX_DETAIL_BYTES),
        }))
    }

    #[allow(dead_code)]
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
            let stem = file_stem_of(name);
            for requested in thread_source_paths {
                let key = requested.strip_prefix("thread:").unwrap_or(requested);
                if key == name || key == stem {
                    let file = dir.open_file(name)?;
                    out.insert(
                        requested.clone(),
                        stream_turns(file, max_messages_per_thread)?,
                    );
                }
            }
            return Ok(out);
        }

        let dir = Dir::open(root)?;
        for requested in thread_source_paths {
            let Some(rel) = requested.strip_prefix("thread:") else {
                continue;
            };
            if let Ok(file) = dir.open_relative_file(rel) {
                out.insert(
                    requested.clone(),
                    stream_turns(file, max_messages_per_thread)?,
                );
            }
        }
        Ok(out)
    }

    #[allow(dead_code)]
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

mod t3 {
    use std::time::Duration;

    use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};

    use super::*;

    const TABLES: [&str; 12] = [
        "projection_projects",
        "projection_threads",
        "orchestration_v2_projection_threads",
        "orchestration_v2_projection_subagents",
        "orchestration_v2_projection_provider_threads",
        "orchestration_v2_projection_provider_sessions",
        "orchestration_v2_projection_messages",
        "projection_thread_messages",
        "projection_thread_sessions",
        "provider_session_runtime",
        "projection_turns",
        "orchestration_v2_projection_runs",
    ];
    const CORE_TABLES: [&str; 5] = [
        "projection_projects",
        "projection_threads",
        "orchestration_v2_projection_threads",
        "projection_thread_messages",
        "orchestration_v2_projection_messages",
    ];
    const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

    fn sql_failed<E>(_: E) -> Rejection {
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
            db_file: &mut fs::File,
            state_dir: &Path,
        ) -> Result<Self, Rejection> {
            let wal_name = format!("{db_name}-wal");
            let mut wal_file = dir.open_file(&wal_name)?;
            let db_len = db_file.metadata().map_err(|_| invalid())?.len();
            let wal_len = wal_file.metadata().map_err(|_| invalid())?.len();
            if db_len.saturating_add(wal_len) > MAX_SNAPSHOT_DB_BYTES {
                return Err(invalid());
            }
            let temp_dir = state_dir.join(format!(".import-wal-{}", uuid::Uuid::now_v7()));
            fs::create_dir(&temp_dir).map_err(|_| unsupported())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700));
            }
            let db_dest = temp_dir.join("copy.sqlite");
            let wal_dest = temp_dir.join("copy.sqlite-wal");
            let copy = Self {
                dir: temp_dir,
                db_path: db_dest.clone(),
            };
            let copied_db = copy_bounded_private(db_file, &db_dest, MAX_SNAPSHOT_DB_BYTES)?;
            let remaining = MAX_SNAPSHOT_DB_BYTES.saturating_sub(copied_db);
            let _ = copy_bounded_private(&mut wal_file, &wal_dest, remaining)?;
            if !same_file(db_file, &dir.path.join(db_name))
                || !same_file(&wal_file, &dir.path.join(&wal_name))
            {
                return Err(invalid());
            }
            Ok(copy)
        }
    }

    impl Drop for PrivateWalCopy {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn copy_bounded_private(
        src: &mut fs::File,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<u64, Rejection> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(dest).map_err(|_| unsupported())?;
        src.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
        let copied =
            std::io::copy(&mut Read::take(src, max_bytes + 1), &mut out).map_err(|_| invalid())?;
        if copied > max_bytes {
            return Err(invalid());
        }
        out.flush().map_err(|_| unsupported())?;
        Ok(copied)
    }

    struct OpenedSqlite {
        conn: Connection,
        _shm_guard: Option<fs::File>,
        _copy: Option<PrivateWalCopy>,
        file: fs::File,
        db_path: PathBuf,
        dir: Dir,
    }

    impl OpenedSqlite {
        fn verify_unchanged(&self) -> Result<(), Rejection> {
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
    fn open_sqlite_readonly(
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
        let db_path = dir.path.join(db_name);
        let mut file = dir.open_file(db_name)?;
        let header = header_of(&mut file)?;
        if &header[..16] != SQLITE_MAGIC {
            return Err(invalid());
        }
        if !same_file(&file, &db_path) {
            return Err(invalid());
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
            return Err(invalid());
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
                    return Err(invalid());
                }
                if shm_stat.is_some_and(|(kind, _)| kind == Entry::File) {
                    match dir.open_file_ro(&shm_name)? {
                        Some(shm_file) => {
                            if let Some((kind, _)) = dir.stat(&wal_name)
                                && kind != Entry::File
                            {
                                return Err(invalid());
                            }
                            shm_guard = Some(shm_file);
                            OpenMode::DirectRo
                        }
                        None => match dir.stat(&wal_name) {
                            None | Some((Entry::File, 0)) => OpenMode::DirectImmutable,
                            Some((Entry::File, _)) => OpenMode::CrashedWalCopy,
                            Some(_) => return Err(invalid()),
                        },
                    }
                } else if shm_stat.is_some() {
                    return Err(invalid());
                } else {
                    match wal_stat {
                        None | Some((Entry::File, 0)) => OpenMode::DirectImmutable,
                        Some((Entry::File, _)) => OpenMode::CrashedWalCopy,
                        Some(_) => return Err(invalid()),
                    }
                }
            }
            _ => return Err(invalid()),
        };

        let copy = match mode {
            OpenMode::CrashedWalCopy => {
                Some(PrivateWalCopy::new(&dir, db_name, &mut file, state_dir)?)
            }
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
                    return Err(invalid());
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
                                return Err(sql_failed(err));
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

    pub(super) fn scan(
        root: &Path,
        is_dir: bool,
        state_dir: &Path,
    ) -> Result<(MigrationPlan, String), Rejection> {
        let opened = open_sqlite_readonly(root, is_dir, state_dir)?;
        let (mut plan, version) = read_preview(&opened.conn)?;
        opened.verify_unchanged()?;

        if is_dir {
            for config in ["settings.json", "mcp.json"] {
                if opened
                    .dir
                    .stat(config)
                    .is_some_and(|(kind, _)| kind == Entry::File)
                {
                    let file = opened.dir.open_file(config)?;
                    if let Loaded::Bytes(bytes) = load_bounded(file, MAX_RECORD_BYTES)? {
                        extract_t3_config(&bytes, config == "settings.json", &mut plan);
                    }
                }
            }
        }
        Ok((plan, version))
    }

    fn extract_t3_config(bytes: &[u8], is_settings: bool, plan: &mut MigrationPlan) {
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        for map in [
            value.get("mcpServers"),
            value.get("mcp").and_then(|m| m.get("servers")),
            value.get("mcp.servers"),
            value.get("servers"),
        ] {
            if let Some(servers) = map.and_then(Value::as_object) {
                for (name, def) in servers {
                    if let Some(server) = parse_mcp_server(format!("mcp:{name}"), name.clone(), def)
                    {
                        push_mcp_server(&mut plan.mcp_servers, server);
                    }
                }
            }
        }
        if is_settings {
            let mut prefs = plan.preferences.clone().unwrap_or_default();
            if let Some(sel) = value
                .get("defaultModelSelection")
                .and_then(Value::as_object)
            {
                if prefs.default_provider.is_none() {
                    prefs.default_provider = non_empty_str(sel.get("instanceId"))
                        .or_else(|| non_empty_str(sel.get("provider")))
                        .map(str::to_owned);
                }
                if prefs.default_model.is_none() {
                    prefs.default_model = non_empty_str(sel.get("model")).map(str::to_owned);
                }
                if prefs.default_effort.is_none() {
                    let options = sel.get("options").and_then(Value::as_object);
                    prefs.default_effort = options
                        .and_then(|o| {
                            non_empty_str(o.get("reasoningEffort"))
                                .or_else(|| non_empty_str(o.get("effort")))
                        })
                        .or_else(|| non_empty_str(sel.get("effort")))
                        .map(str::to_owned);
                }
            }
            if prefs.default_provider.is_none() {
                prefs.default_provider =
                    non_empty_str(value.get("defaultProvider")).map(str::to_owned);
            }
            if prefs.default_model.is_none() {
                prefs.default_model = non_empty_str(value.get("defaultModel")).map(str::to_owned);
            }
            if prefs.default_effort.is_none() {
                prefs.default_effort = non_empty_str(value.get("defaultEffort")).map(str::to_owned);
            }
            if !prefs.is_empty() {
                plan.preferences = Some(prefs);
            }
        }
    }

    struct Schema(HashMap<&'static str, HashSet<String>>);

    impl Schema {
        fn load(sql: &Connection) -> Result<Self, Rejection> {
            let mut tables = HashMap::new();
            for table in TABLES {
                let exists: bool = sql
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                        [table],
                        |row| row.get(0),
                    )
                    .map_err(sql_failed)?;
                if !exists {
                    continue;
                }
                let mut stmt = sql
                    .prepare(&format!("PRAGMA table_info(\"{table}\")"))
                    .map_err(sql_failed)?;
                let columns = stmt
                    .query_map([], |row| row.get::<_, String>(1))
                    .and_then(|rows| rows.collect::<Result<HashSet<_>, _>>())
                    .map_err(sql_failed)?;
                tables.insert(table, columns);
            }
            Ok(Self(tables))
        }

        fn has_table(&self, table: &str) -> bool {
            self.0.contains_key(table)
        }

        fn has(&self, table: &str, column: &str) -> bool {
            self.0
                .get(table)
                .is_some_and(|columns| columns.contains(column))
        }

        fn text(&self, table: &str, column: &str) -> String {
            if self.has(table, column) {
                format!("CAST(\"{column}\" AS TEXT)")
            } else {
                "NULL".into()
            }
        }
    }

    fn version(sql: &Connection, schema: &Schema) -> Result<String, Rejection> {
        let user_version: i64 = sql
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(sql_failed)?;
        let mut tables: Vec<&str> = schema.0.keys().copied().collect();
        tables.sort_unstable();
        Ok(format!("t3_code.v{user_version}:{}", tables.join(",")))
    }

    fn collapse_t3_projects(
        raw_projects: Vec<MigrationProject>,
    ) -> (
        Vec<MigrationProject>,
        HashMap<String, Option<MigrationProject>>,
    ) {
        let known_roots = collect_known_workspace_roots(
            raw_projects.iter().map(|p| p.workspace_root.as_deref()),
        );
        let mut normal = Vec::new();
        let mut worktrees = Vec::new();
        for proj in raw_projects {
            let is_worktree = proj.workspace_root.as_deref().is_some_and(|ws| {
                let path = Path::new(ws);
                akort_proto::worktree::resolve_live_linked_worktree(path).is_some()
                    || akort_proto::worktree::is_linked_git_worktree_dir(path)
                    || akort_proto::worktree::is_ephemeral_worktree_path(ws)
            });
            if is_worktree {
                worktrees.push(proj);
            } else {
                normal.push(proj);
            }
        }

        let mut collapsed_projects: Vec<MigrationProject> = Vec::with_capacity(normal.len());
        let mut project_remap: HashMap<String, Option<MigrationProject>> = HashMap::new();
        for proj in normal {
            project_remap.insert(proj.project_key.clone(), Some(proj.clone()));
            collapsed_projects.push(proj);
        }
        for mut proj in worktrees {
            let old_id = proj.project_key.clone();
            let Some(ws) = proj.workspace_root.clone() else {
                project_remap.insert(old_id, Some(proj.clone()));
                collapsed_projects.push(proj);
                continue;
            };
            match akort_proto::worktree::resolve_workspace_path(&ws, &known_roots) {
                akort_proto::worktree::ResolvedWorkspace::Canonical(resolved) => {
                    if resolved != ws {
                        if let Some(existing) = collapsed_projects
                            .iter()
                            .find(|p| p.workspace_root.as_deref() == Some(resolved.as_str()))
                        {
                            project_remap.insert(old_id, Some(existing.clone()));
                            continue;
                        }
                        let old_base = Path::new(&ws).file_name().and_then(OsStr::to_str);
                        if (old_base == Some(proj.title.as_str())
                            || akort_proto::onboarding::is_raw_project_key_title(
                                &proj.title,
                                Some(&proj.project_key),
                            ))
                            && let Some(new_base) = Path::new(&resolved)
                                .file_name()
                                .and_then(OsStr::to_str)
                                .filter(|s| !s.is_empty())
                        {
                            proj.title = new_base.to_owned();
                        }
                        proj.workspace_root = Some(resolved);
                    }
                    project_remap.insert(old_id, Some(proj.clone()));
                    collapsed_projects.push(proj);
                }
                akort_proto::worktree::ResolvedWorkspace::UnresolvedEphemeral => {
                    tracing::debug!(
                        workspace_root = %ws,
                        project_id = %proj.project_key,
                        "dropping unresolvable ephemeral T3 worktree project"
                    );
                    project_remap.insert(old_id, None);
                }
            }
        }
        (collapsed_projects, project_remap)
    }

    fn resolve_thread_project(
        project_id: Option<String>,
        project_remap: &HashMap<String, Option<MigrationProject>>,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let Some(id) = project_id.filter(|s| !s.is_empty()) else {
            return (None, None, None);
        };
        match project_remap.get(&id) {
            Some(Some(target)) => (
                Some(target.project_key.clone()),
                target.workspace_root.clone(),
                target.default_model.clone(),
            ),
            Some(None) => (None, None, None),
            None => (Some(id), None, None),
        }
    }

    fn read_preview(conn: &Connection) -> Result<(MigrationPlan, String), Rejection> {
        let tx =
            Transaction::new_unchecked(conn, TransactionBehavior::Deferred).map_err(sql_failed)?;
        let schema = Schema::load(&tx)?;
        if !CORE_TABLES.iter().any(|t| schema.has_table(t)) {
            return Err(invalid());
        }
        let ver = version(&tx, &schema)?;
        let raw_projects = read_projects(&tx, &schema)?;
        let (projects, project_remap) = collapse_t3_projects(raw_projects);
        let threads = read_threads(&tx, &schema, &project_remap)?;
        let plan = MigrationPlan {
            flavor: SourceKind::T3Code,
            projects,
            threads,
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
        };
        Ok((plan, ver))
    }

    fn extract_model_from_selection(raw: Option<&str>) -> (Option<String>, Option<String>) {
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return (None, None);
        };
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
            let provider = non_empty_str(obj.get("instanceId"))
                .or_else(|| non_empty_str(obj.get("provider")))
                .map(str::to_owned);
            let model = non_empty_str(obj.get("model")).map(str::to_owned);
            return (provider, model);
        }
        (None, Some(raw.to_owned()))
    }

    fn read_projects(
        sql: &Connection,
        schema: &Schema,
    ) -> Result<Vec<MigrationProject>, Rejection> {
        const TABLE: &str = "projection_projects";
        if !schema.has(TABLE, "project_id") {
            return Ok(Vec::new());
        }
        let mut filters = vec!["project_id IS NOT NULL".to_owned()];
        if schema.has(TABLE, "deleted_at") {
            filters.push("(deleted_at IS NULL OR trim(CAST(deleted_at AS TEXT)) = '')".into());
        }
        if schema.has(TABLE, "archived_at") {
            filters.push("(archived_at IS NULL OR trim(CAST(archived_at AS TEXT)) = '')".into());
        }
        let model_col = if schema.has(TABLE, "default_model_selection_json") {
            schema.text(TABLE, "default_model_selection_json")
        } else {
            schema.text(TABLE, "default_model")
        };
        let title_col = if schema.has(TABLE, "title") {
            schema.text(TABLE, "title")
        } else {
            schema.text(TABLE, "name")
        };
        let order = if schema.has(TABLE, "title") {
            "title ASC, project_id ASC"
        } else if schema.has(TABLE, "name") {
            "name ASC, project_id ASC"
        } else {
            "project_id ASC"
        };
        let query = format!(
            "SELECT CAST(project_id AS TEXT), {title_col}, {ws}, {model_col}, {updated}, {created}
             FROM \"{TABLE}\" WHERE {where_clause} ORDER BY {order} LIMIT {MAX_IMPORT_ITEMS}",
            ws = schema.text(TABLE, "workspace_root"),
            updated = schema.text(TABLE, "updated_at"),
            created = schema.text(TABLE, "created_at"),
            where_clause = filters.join(" AND "),
        );
        let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(sql_failed)?;
        let mut out = Vec::new();
        for row in rows {
            let (project_id, title, ws, model_raw, updated_at, created_at) =
                row.map_err(sql_failed)?;
            let workspace_root = ws.as_deref().and_then(canonical_or_trimmed_cwd);
            let title = title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| {
                    let clean = clip_clean(&scrub_title(s), MAX_TITLE_BYTES);
                    (!clean.is_empty()
                        && !akort_proto::onboarding::is_raw_project_key_title(
                            &clean,
                            Some(&project_id),
                        ))
                    .then_some(clean)
                })
                .or_else(|| {
                    workspace_root
                        .as_deref()
                        .and_then(|w| Path::new(w).file_name().and_then(OsStr::to_str))
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| project_id.clone());
            let (_, default_model) = extract_model_from_selection(model_raw.as_deref());
            out.push(MigrationProject {
                source_path: format!("project:{project_id}"),
                project_key: project_id,
                title,
                workspace_root,
                default_model,
                updated_at: updated_at.or(created_at),
            });
        }
        Ok(out)
    }

    fn count_thread_messages(
        sql: &Connection,
        schema: &Schema,
        thread_id: &str,
    ) -> Result<u32, Rejection> {
        // Query `WHERE thread_id = ?1` directly (no CAST) so SQLite uses the thread_id index.
        for (table, stream_col) in [
            ("orchestration_v2_projection_messages", "streaming"),
            ("projection_thread_messages", "is_streaming"),
        ] {
            if !schema.has(table, "thread_id") {
                continue;
            }
            let count: i64 = sql
                .query_row(
                    &format!("SELECT COUNT(*) FROM \"{table}\" WHERE thread_id = ?1"),
                    [thread_id],
                    |row| row.get(0),
                )
                .map_err(sql_failed)?;
            if count <= 0 {
                continue;
            }
            if schema.has(table, "role") {
                let stream_filter = if schema.has(table, stream_col) {
                    format!(" AND COALESCE(\"{stream_col}\", 0) = 0")
                } else {
                    String::new()
                };
                let has_visible: bool = sql
                    .query_row(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter} LIMIT 1)"
                        ),
                        [thread_id],
                        |row| row.get(0),
                    )
                    .map_err(sql_failed)?;
                if !has_visible {
                    continue;
                }
            }
            return Ok(u32::try_from(count).unwrap_or(u32::MAX));
        }
        Ok(0)
    }

    #[derive(Default)]
    struct ResolvedProvider {
        provider: Option<String>,
        model: Option<String>,
        native_session_id: Option<String>,
    }

    fn resolve_provider_info(
        sql: &Connection,
        schema: &Schema,
        thread_id: &str,
        active_provider_thread_id: Option<&str>,
    ) -> Result<ResolvedProvider, Rejection> {
        let mut info = ResolvedProvider::default();

        if let Some(pt_id) = active_provider_thread_id
            && !pt_id.is_empty()
            && schema.has(
                "orchestration_v2_projection_provider_threads",
                "provider_thread_id",
            )
        {
            const T: &str = "orchestration_v2_projection_provider_threads";
            let query = format!(
                "SELECT {driver}, {inst}, {prov}, {payload}
                 FROM \"{T}\" WHERE provider_thread_id = ?1 LIMIT 1",
                driver = schema.text(T, "driver"),
                inst = schema.text(T, "provider_instance_id"),
                prov = schema.text(T, "provider"),
                payload = schema.text(T, "payload_json"),
            );
            if let Some((driver, inst, prov, payload)) = sql
                .query_row(&query, [pt_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()
                .map_err(sql_failed)?
            {
                info.provider = driver.or(prov).or(inst).filter(|s| !s.trim().is_empty());
                if let Some(payload) = payload
                    && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&payload)
                {
                    info.native_session_id = obj
                        .get("nativeThreadRef")
                        .and_then(|r| non_empty_str(r.get("nativeId")))
                        .or_else(|| non_empty_str(obj.get("nativeSessionId")))
                        .map(str::to_owned);
                    if info.model.is_none() {
                        info.model = non_empty_str(obj.get("model")).map(str::to_owned);
                    }
                }
            }
        }

        if (info.provider.is_none() || info.model.is_none() || info.native_session_id.is_none())
            && schema.has("orchestration_v2_projection_provider_sessions", "thread_id")
        {
            const T: &str = "orchestration_v2_projection_provider_sessions";
            let order = if schema.has(T, "updated_at") {
                "ORDER BY updated_at DESC"
            } else {
                ""
            };
            let query = format!(
                "SELECT {prov}, {model}, {payload}
                 FROM \"{T}\" WHERE thread_id = ?1 {order} LIMIT 1",
                prov = schema.text(T, "provider"),
                model = schema.text(T, "model"),
                payload = schema.text(T, "payload_json"),
            );
            if let Some((prov, model, payload)) = sql
                .query_row(&query, [thread_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .optional()
                .map_err(sql_failed)?
            {
                if info.provider.is_none() {
                    info.provider = prov.filter(|s| !s.trim().is_empty());
                }
                if info.model.is_none() {
                    info.model = model.filter(|s| !s.trim().is_empty());
                }
                if info.native_session_id.is_none()
                    && let Some(payload) = payload
                    && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&payload)
                {
                    info.native_session_id = non_empty_str(obj.get("nativeSessionId"))
                        .or_else(|| non_empty_str(obj.get("resume")))
                        .map(str::to_owned);
                }
            }
        }

        if (info.provider.is_none() || info.native_session_id.is_none())
            && schema.has("projection_thread_sessions", "thread_id")
        {
            const T: &str = "projection_thread_sessions";
            let query = format!(
                "SELECT {prov}, {sid}, {ptid} FROM \"{T}\" WHERE thread_id = ?1 LIMIT 1",
                prov = schema.text(T, "provider_name"),
                sid = schema.text(T, "provider_session_id"),
                ptid = schema.text(T, "provider_thread_id"),
            );
            if let Some((prov, sid, ptid)) = sql
                .query_row(&query, [thread_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .optional()
                .map_err(sql_failed)?
            {
                if info.provider.is_none() {
                    info.provider = prov.filter(|s| !s.trim().is_empty());
                }
                if info.native_session_id.is_none() {
                    info.native_session_id = sid
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| ptid.filter(|s| !s.trim().is_empty()));
                }
            }
        }

        if (info.provider.is_none() || info.native_session_id.is_none())
            && schema.has("provider_session_runtime", "thread_id")
        {
            const T: &str = "provider_session_runtime";
            let query = format!(
                "SELECT {prov}, {cursor} FROM \"{T}\" WHERE thread_id = ?1 LIMIT 1",
                prov = schema.text(T, "provider_name"),
                cursor = schema.text(T, "resume_cursor_json"),
            );
            if let Some((prov, cursor)) = sql
                .query_row(&query, [thread_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                })
                .optional()
                .map_err(sql_failed)?
            {
                if info.provider.is_none() {
                    info.provider = prov.filter(|s| !s.trim().is_empty());
                }
                if info.native_session_id.is_none()
                    && let Some(cursor) = cursor
                    && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&cursor)
                {
                    info.native_session_id = non_empty_str(obj.get("resume"))
                        .or_else(|| non_empty_str(obj.get("sessionId")))
                        .or_else(|| non_empty_str(obj.get("threadId")))
                        .map(str::to_owned);
                }
            }
        }

        Ok(info)
    }

    fn read_threads(
        sql: &Connection,
        schema: &Schema,
        project_remap: &HashMap<String, Option<MigrationProject>>,
    ) -> Result<Vec<MigrationThread>, Rejection> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        if schema.has("orchestration_v2_projection_threads", "thread_id") {
            const T: &str = "orchestration_v2_projection_threads";
            let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
            if schema.has(T, "deleted_at") {
                filters.push("(deleted_at IS NULL OR trim(CAST(deleted_at AS TEXT)) = '')".into());
            }
            if schema.has(T, "archived_at") {
                filters
                    .push("(archived_at IS NULL OR trim(CAST(archived_at AS TEXT)) = '')".into());
            }
            if schema.has(T, "payload_json") {
                filters.push(
                    "(payload_json IS NULL OR NOT json_valid(payload_json) OR json_extract(payload_json, '$.lineage.parentThreadId') IS NULL)".into(),
                );
            }
            if schema.has("orchestration_v2_projection_subagents", "child_thread_id") {
                filters.push(
                    "NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents s WHERE s.child_thread_id = orchestration_v2_projection_threads.thread_id)".into(),
                );
            }
            let order = if schema.has(T, "updated_at") {
                "updated_at DESC, thread_id ASC"
            } else {
                "thread_id ASC"
            };
            let query = format!(
                "SELECT CAST(thread_id AS TEXT), {proj}, {title}, {prov}, {apt}, {created}, {updated}, {payload}
                 FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
                proj = schema.text(T, "project_id"),
                title = schema.text(T, "title"),
                prov = schema.text(T, "default_provider"),
                apt = schema.text(T, "active_provider_thread_id"),
                created = schema.text(T, "created_at"),
                updated = schema.text(T, "updated_at"),
                payload = schema.text(T, "payload_json"),
                where_clause = filters.join(" AND "),
                limit = MAX_IMPORT_THREADS * 4,
            );
            let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
            let mut rows = stmt.query([]).map_err(sql_failed)?;
            while let Some(row) = rows.next().map_err(sql_failed)? {
                if out.len() >= MAX_IMPORT_THREADS {
                    break;
                }
                let thread_id: String = row.get(0).map_err(sql_failed)?;
                if !seen.insert(thread_id.clone()) {
                    continue;
                }
                let message_count = count_thread_messages(sql, schema, &thread_id)?;
                if message_count == 0 {
                    continue;
                }
                let project_id: Option<String> = row.get(1).map_err(sql_failed)?;
                let title: Option<String> = row.get(2).map_err(sql_failed)?;
                let default_provider: Option<String> = row.get(3).map_err(sql_failed)?;
                let active_pt_id: Option<String> = row.get(4).map_err(sql_failed)?;
                let created_at: Option<String> = row.get(5).map_err(sql_failed)?;
                let updated_at: Option<String> = row.get(6).map_err(sql_failed)?;
                let payload_json: Option<String> = row.get(7).map_err(sql_failed)?;

                let mut resolved =
                    resolve_provider_info(sql, schema, &thread_id, active_pt_id.as_deref())?;
                if let Some(payload) = payload_json.as_deref()
                    && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(payload)
                {
                    if resolved.model.is_none() {
                        resolved.model = obj
                            .get("modelSelection")
                            .and_then(|s| non_empty_str(s.get("model")))
                            .or_else(|| non_empty_str(obj.get("model")))
                            .map(str::to_owned);
                    }
                    if resolved.provider.is_none() {
                        resolved.provider = obj
                            .get("modelSelection")
                            .and_then(|s| {
                                non_empty_str(s.get("instanceId"))
                                    .or_else(|| non_empty_str(s.get("provider")))
                            })
                            .map(str::to_owned);
                    }
                }
                if resolved.provider.is_none() {
                    resolved.provider = default_provider.filter(|s| !s.trim().is_empty());
                }
                let (project_key, workspace_root, default_model) =
                    resolve_thread_project(project_id, project_remap);
                if resolved.model.is_none() {
                    resolved.model = default_model;
                }
                let title = title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| clip_clean(&scrub_title(s), MAX_TITLE_BYTES))
                    .unwrap_or_else(|| thread_id.clone());
                let detail = thread_detail(
                    resolved.provider.as_deref(),
                    resolved.model.as_deref(),
                    message_count,
                );
                out.push(MigrationThread {
                    source_path: format!("thread:{thread_id}"),
                    thread_id,
                    title,
                    project_key,
                    workspace_root,
                    provider: resolved.provider,
                    model: resolved.model,
                    native_session_id: resolved.native_session_id,
                    message_count,
                    created_at,
                    updated_at,
                    archived: false,
                    detail,
                });
            }
        }

        if out.len() < MAX_IMPORT_THREADS && schema.has("projection_threads", "thread_id") {
            const T: &str = "projection_threads";
            let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
            if schema.has(T, "deleted_at") {
                filters.push("(deleted_at IS NULL OR trim(CAST(deleted_at AS TEXT)) = '')".into());
            }
            if schema.has(T, "archived_at") {
                filters
                    .push("(archived_at IS NULL OR trim(CAST(archived_at AS TEXT)) = '')".into());
            }
            let model_col = if schema.has(T, "model_selection_json") {
                schema.text(T, "model_selection_json")
            } else {
                schema.text(T, "model")
            };
            let order = if schema.has(T, "updated_at") {
                "updated_at DESC, thread_id ASC"
            } else {
                "thread_id ASC"
            };
            let query = format!(
                "SELECT CAST(thread_id AS TEXT), {proj}, {title}, {model_col}, {created}, {updated}
                 FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
                proj = schema.text(T, "project_id"),
                title = schema.text(T, "title"),
                created = schema.text(T, "created_at"),
                updated = schema.text(T, "updated_at"),
                where_clause = filters.join(" AND "),
                limit = MAX_IMPORT_THREADS * 4,
            );
            let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
            let mut rows = stmt.query([]).map_err(sql_failed)?;
            while let Some(row) = rows.next().map_err(sql_failed)? {
                if out.len() >= MAX_IMPORT_THREADS {
                    break;
                }
                let thread_id: String = row.get(0).map_err(sql_failed)?;
                if !seen.insert(thread_id.clone()) {
                    continue;
                }
                let message_count = count_thread_messages(sql, schema, &thread_id)?;
                if message_count == 0 {
                    continue;
                }
                let project_id: Option<String> = row.get(1).map_err(sql_failed)?;
                let title: Option<String> = row.get(2).map_err(sql_failed)?;
                let model_raw: Option<String> = row.get(3).map_err(sql_failed)?;
                let created_at: Option<String> = row.get(4).map_err(sql_failed)?;
                let updated_at: Option<String> = row.get(5).map_err(sql_failed)?;

                let mut resolved = resolve_provider_info(sql, schema, &thread_id, None)?;
                let (sel_prov, sel_model) = extract_model_from_selection(model_raw.as_deref());
                if resolved.provider.is_none() {
                    resolved.provider = sel_prov;
                }
                if resolved.model.is_none() {
                    resolved.model = sel_model;
                }
                let (project_key, workspace_root, default_model) =
                    resolve_thread_project(project_id, project_remap);
                if resolved.model.is_none() {
                    resolved.model = default_model;
                }
                let title = title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| clip_clean(&scrub_title(s), MAX_TITLE_BYTES))
                    .unwrap_or_else(|| thread_id.clone());
                let detail = thread_detail(
                    resolved.provider.as_deref(),
                    resolved.model.as_deref(),
                    message_count,
                );
                out.push(MigrationThread {
                    source_path: format!("thread:{thread_id}"),
                    thread_id,
                    title,
                    project_key,
                    workspace_root,
                    provider: resolved.provider,
                    model: resolved.model,
                    native_session_id: resolved.native_session_id,
                    message_count,
                    created_at,
                    updated_at,
                    archived: false,
                    detail,
                });
            }
        }

        // Message-only schema fallback when neither threads projection table exists.
        if !schema.has_table("orchestration_v2_projection_threads")
            && !schema.has_table("projection_threads")
        {
            for table in [
                "orchestration_v2_projection_messages",
                "projection_thread_messages",
            ] {
                if !schema.has(table, "thread_id") || out.len() >= MAX_IMPORT_THREADS {
                    continue;
                }
                let query = format!(
                    "SELECT DISTINCT CAST(thread_id AS TEXT) FROM \"{table}\"
                     WHERE thread_id IS NOT NULL ORDER BY thread_id ASC LIMIT {MAX_IMPORT_THREADS}"
                );
                let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
                let mut rows = stmt.query([]).map_err(sql_failed)?;
                while let Some(row) = rows.next().map_err(sql_failed)? {
                    if out.len() >= MAX_IMPORT_THREADS {
                        break;
                    }
                    let thread_id: String = row.get(0).map_err(sql_failed)?;
                    if !seen.insert(thread_id.clone()) {
                        continue;
                    }
                    let message_count = count_thread_messages(sql, schema, &thread_id)?;
                    if message_count == 0 {
                        continue;
                    }
                    out.push(MigrationThread {
                        source_path: format!("thread:{thread_id}"),
                        title: thread_id.clone(),
                        thread_id,
                        project_key: None,
                        workspace_root: None,
                        provider: None,
                        model: None,
                        native_session_id: None,
                        message_count,
                        created_at: None,
                        updated_at: None,
                        archived: false,
                        detail: thread_detail(None, None, message_count),
                    });
                }
            }
        }

        Ok(out)
    }

    fn thread_detail(provider: Option<&str>, model: Option<&str>, message_count: u32) -> String {
        let mut parts = Vec::new();
        if let Some(p) = provider {
            parts.push(p.to_owned());
        }
        if let Some(m) = model {
            parts.push(m.to_owned());
        }
        parts.push(format!("{message_count} messages"));
        clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES)
    }

    #[allow(dead_code)]
    pub(super) fn load_threads_turns(
        root: &Path,
        is_dir: bool,
        state_dir: &Path,
        thread_source_paths: &[String],
        max_messages_per_thread: usize,
    ) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
        let opened = open_sqlite_readonly(root, is_dir, state_dir)?;
        let tx = Transaction::new_unchecked(&opened.conn, TransactionBehavior::Deferred)
            .map_err(sql_failed)?;
        let schema = Schema::load(&tx)?;
        if !CORE_TABLES.iter().any(|t| schema.has_table(t)) {
            return Err(invalid());
        }
        let mut out = BTreeMap::new();
        for source_path in thread_source_paths {
            let thread_id = if let Some(id) = source_path.strip_prefix("thread:") {
                id
            } else if let Some((_, id)) = source_path.rsplit_once("#thread:") {
                id
            } else {
                source_path.as_str()
            };
            let loaded = load_one_thread(&tx, &schema, thread_id, max_messages_per_thread)?;
            out.insert(source_path.clone(), loaded);
        }
        drop(tx);
        opened.verify_unchanged()?;
        Ok(out)
    }

    #[allow(dead_code)]
    fn load_one_thread(
        sql: &Connection,
        schema: &Schema,
        thread_id: &str,
        max_messages: usize,
    ) -> Result<LoadedThreadTurns, Rejection> {
        for (table, body_col, stream_col, is_payload) in [
            (
                "orchestration_v2_projection_messages",
                "payload_json",
                "streaming",
                true,
            ),
            ("projection_thread_messages", "text", "is_streaming", false),
        ] {
            if !(schema.has(table, "thread_id")
                && schema.has(table, "role")
                && schema.has(table, body_col))
            {
                continue;
            }
            let stream_filter = if schema.has(table, stream_col) {
                format!(" AND COALESCE(\"{stream_col}\", 0) = 0")
            } else {
                String::new()
            };
            let count_sql = format!(
                "SELECT COUNT(*) FROM \"{table}\"
                 WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter}"
            );
            let total_i64: i64 = sql
                .query_row(&count_sql, [thread_id], |row| row.get(0))
                .map_err(sql_failed)?;
            let total = usize::try_from(total_i64).unwrap_or(0);
            if total == 0 {
                continue;
            }
            if max_messages == 0 {
                return Ok(LoadedThreadTurns {
                    turns: Vec::new(),
                    truncated_earlier: total,
                });
            }
            let desc = total > max_messages;
            let dir_kw = if desc { "DESC" } else { "ASC" };
            let order = match (
                schema.has(table, "created_at"),
                schema.has(table, "message_id"),
            ) {
                (true, true) => format!("created_at {dir_kw}, message_id {dir_kw}"),
                (true, false) => format!("created_at {dir_kw}, rowid {dir_kw}"),
                (false, true) => format!("message_id {dir_kw}"),
                (false, false) => format!("rowid {dir_kw}"),
            };
            let query = format!(
                "SELECT CAST(role AS TEXT), {created},
                        CASE WHEN length(CAST(\"{body_col}\" AS BLOB)) > {max_rec}
                             THEN NULL ELSE CAST(\"{body_col}\" AS TEXT) END
                 FROM \"{table}\"
                 WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter}
                 ORDER BY {order}
                 LIMIT ?2",
                created = schema.text(table, "created_at"),
                max_rec = MAX_RECORD_BYTES,
            );
            let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
            let limit = i64::try_from(max_messages).unwrap_or(i64::MAX);
            let mut rows = stmt
                .query(rusqlite::params![thread_id, limit])
                .map_err(sql_failed)?;
            let mut fetched = 0usize;
            let mut turns = Vec::new();
            while let Some(row) = rows.next().map_err(sql_failed)? {
                fetched += 1;
                let role: Option<String> = row.get(0).map_err(sql_failed)?;
                let created_at: Option<String> = row.get(1).map_err(sql_failed)?;
                let body: Option<String> = row.get(2).map_err(sql_failed)?;
                let (Some(role), Some(body)) = (role, body) else {
                    continue;
                };
                let text = if is_payload {
                    match serde_json::from_str::<Value>(&body) {
                        Ok(Value::Object(map)) => map
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        _ => continue,
                    }
                } else {
                    body
                };
                let role = role.to_ascii_lowercase();
                if let Some(turn) = scrubbed_turn(&role, &text, created_at) {
                    turns.push(turn);
                }
            }
            if desc {
                turns.reverse();
            }
            let truncated_earlier = total.saturating_sub(fetched);
            return Ok(LoadedThreadTurns {
                turns,
                truncated_earlier,
            });
        }
        Ok(LoadedThreadTurns {
            turns: Vec::new(),
            truncated_earlier: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::session_store::test_support::TempDir;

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
            scanned.items.iter().all(|i| i.turns.is_empty()),
            "preview must never buffer full transcripts"
        );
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

    fn t3_db(path: &Path, sql: &str) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    const T3_BASE: &str = "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);
        CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
          text TEXT, created_at TEXT);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT,
          role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT);";

    #[test]
    fn t3_preview_and_commit_loader_handle_malformed_and_bounded_turns() {
        let state = TempDir::new("snap-t3-state");
        let source = TempDir::new("snap-t3-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let db = root.join(T3_DB);
        t3_db(
            &db,
            &format!(
                "{T3_BASE}
                INSERT INTO projection_threads VALUES ('big'), ('bad'), ('ok'), ('sys'), ('empty');
                WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
                  INSERT INTO projection_thread_messages SELECT 'b' || i, 'big', 'user', 'q' || i, printf('%06d', i) FROM n;
                INSERT INTO projection_thread_messages VALUES ('s1', 'sys', 'system', 'tool output', '1');
                INSERT INTO projection_thread_messages VALUES ('s2', 'sys', 'user', 'kept', '2');
                INSERT INTO orchestration_v2_projection_messages VALUES
                  ('x1', 'bad', 'user', 0, '1', 'not json'),
                  ('x2', 'ok', 'user', 0, '1', '{{\"text\":\"fine\"}}'),
                  ('x3', 'ok', 'assistant', 1, '2', '{{\"text\":\"still streaming\"}}');"
            ),
        );
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.expect("migration plan");
        let ids: Vec<&str> = plan.threads.iter().map(|t| t.thread_id.as_str()).collect();
        assert!(!ids.contains(&"empty"), "0-message threads are skipped");
        assert!(ids.contains(&"big") && ids.contains(&"ok") && ids.contains(&"sys"));

        let loaded = load_snapshot_threads_turns(
            SourceKind::T3Code,
            &root,
            &state.0,
            &[
                "thread:big".into(),
                "thread:ok".into(),
                "thread:sys".into(),
                "thread:bad".into(),
            ],
            10,
        )
        .unwrap();
        assert_eq!(loaded["thread:big"].turns.len(), 10);
        assert_eq!(loaded["thread:big"].truncated_earlier, 31);
        assert_eq!(loaded["thread:big"].turns[0].text, "q31");
        assert_eq!(loaded["thread:big"].turns[9].text, "q40");
        assert_eq!(loaded["thread:ok"].turns.len(), 1);
        assert_eq!(loaded["thread:ok"].turns[0].text, "fine");
        assert_eq!(loaded["thread:sys"].turns.len(), 1);
        assert_eq!(loaded["thread:sys"].turns[0].text, "kept");
        assert!(loaded["thread:bad"].turns.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_t3_database_swapped_before_sqlite_opens_it_is_never_read() {
        let state = TempDir::new("snap-t3-swap-state");
        let source = TempDir::new("snap-t3-swap-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let db = root.join(T3_DB);
        let seed = |path: &Path, text: &str| {
            t3_db(
                path,
                &format!(
                    "{T3_BASE} INSERT INTO projection_threads VALUES ('t');
                     INSERT INTO projection_thread_messages VALUES ('m', 't', 'user', '{text}', '1');"
                ),
            )
        };
        seed(&db, "checked");
        let other = source.0.join("other.sqlite");
        seed(&other, "swapped-in secret");
        let (swapped, target) = (db.clone(), other.clone());
        super::super::source::hooks::on_before_open(move || {
            fs::rename(&target, &swapped).unwrap();
        });
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0);
        assert!(
            scanned.is_err(),
            "a database replaced after its checks is refused"
        );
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
                archived: false,
                detail: String::new(),
            }],
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
        };
        let (_, items, _) = finalize_plan("/root", plan, "v");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].source_path, clipped);
        assert!(items[0].skipped && items[0].turns.is_empty());
    }

    #[test]
    fn t3_live_wal_cold_wal_and_crashed_wal_open_strictly_readonly() {
        let state = TempDir::new("snap-wal-state");

        // 1. Live WAL with active writer holding -shm and uncommitted/committed frames.
        let live_src = TempDir::new("snap-wal-live");
        let live_root = fs::canonicalize(&live_src.0).unwrap();
        let live_db = live_root.join(T3_DB);
        let writer = rusqlite::Connection::open(&live_db).unwrap();
        writer
            .execute_batch(&format!(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t-live');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't-live', 'user', 'from wal', '1');"
            ))
            .unwrap();
        assert!(live_root.join("statev2.sqlite-shm").exists());
        assert!(
            live_root
                .join("statev2.sqlite-wal")
                .metadata()
                .unwrap()
                .len()
                > 0
        );
        let scanned = scan(SourceKind::T3Code, live_root.to_str().unwrap(), &state.0).unwrap();
        assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
        assert!(unchanged(
            SourceKind::T3Code,
            &live_root,
            &scanned.fingerprint
        ));
        let turns = load_snapshot_threads_turns(
            SourceKind::T3Code,
            &live_root,
            &state.0,
            &["thread:t-live".into()],
            10,
        )
        .unwrap();
        assert_eq!(turns["thread:t-live"].turns[0].text, "from wal");
        drop(writer);

        // 2. Cold quiesced WAL (no -shm, no -wal): opens via immutable=1 and creates zero sidecars.
        let cold_src = TempDir::new("snap-wal-cold");
        let cold_root = fs::canonicalize(&cold_src.0).unwrap();
        let cold_db = cold_root.join(T3_DB);
        {
            let conn = rusqlite::Connection::open(&cold_db).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA journal_mode = WAL;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t-cold');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't-cold', 'user', 'cold wal', '1');
                 PRAGMA wal_checkpoint(TRUNCATE);"
            ))
            .unwrap();
        }
        let _ = fs::remove_file(cold_root.join("statev2.sqlite-shm"));
        let _ = fs::remove_file(cold_root.join("statev2.sqlite-wal"));
        let scanned = scan(SourceKind::T3Code, cold_root.to_str().unwrap(), &state.0).unwrap();
        assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
        assert!(!cold_root.join("statev2.sqlite-shm").exists());
        assert!(!cold_root.join("statev2.sqlite-wal").exists());

        // 3. Crashed WAL (non-empty -wal without -shm): reads private copy, leaves source dir untouched.
        let crash_src = TempDir::new("snap-wal-crash");
        let crash_root = fs::canonicalize(&crash_src.0).unwrap();
        let crash_db = crash_root.join(T3_DB);
        {
            let conn = rusqlite::Connection::open(&crash_db).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t-crash');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't-crash', 'user', 'recovered wal', '1');"
            ))
            .unwrap();
            // Copy raw files while writer holds WAL uncheckpointed to simulate crashed WAL without -shm.
            fs::copy(&crash_db, crash_root.join("raw.sqlite")).unwrap();
            fs::copy(
                crash_root.join("statev2.sqlite-wal"),
                crash_root.join("raw.sqlite-wal"),
            )
            .unwrap();
        }
        let _ = fs::remove_file(&crash_db);
        let _ = fs::remove_file(crash_root.join("statev2.sqlite-wal"));
        let _ = fs::remove_file(crash_root.join("statev2.sqlite-shm"));
        fs::rename(crash_root.join("raw.sqlite"), &crash_db).unwrap();
        fs::rename(
            crash_root.join("raw.sqlite-wal"),
            crash_root.join("statev2.sqlite-wal"),
        )
        .unwrap();
        assert!(!crash_root.join("statev2.sqlite-shm").exists());
        assert!(
            crash_root
                .join("statev2.sqlite-wal")
                .metadata()
                .unwrap()
                .len()
                > 0
        );
        let scanned = scan(SourceKind::T3Code, crash_root.to_str().unwrap(), &state.0).unwrap();
        assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
        assert!(
            !crash_root.join("statev2.sqlite-shm").exists(),
            "crashed WAL recovery must never create -shm in source dir"
        );
        let turns = load_snapshot_threads_turns(
            SourceKind::T3Code,
            &crash_root,
            &state.0,
            &["thread:t-crash".into()],
            10,
        )
        .unwrap();
        assert_eq!(turns["thread:t-crash"].turns[0].text, "recovered wal");
    }

    #[test]
    fn t3_subagents_archived_and_deleted_threads_are_excluded() {
        let state = TempDir::new("snap-sub-state");
        let source = TempDir::new("snap-sub-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let db = root.join(T3_DB);
        t3_db(
            &db,
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
                default_model_selection_json TEXT, deleted_at TEXT, archived_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, default_provider TEXT,
                active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT,
                archived_at TEXT, deleted_at TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_subagents (
                subagent_id TEXT PRIMARY KEY, thread_id TEXT, child_thread_id TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, provider TEXT,
                driver TEXT, provider_instance_id TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
                streaming INTEGER, created_at TEXT, payload_json TEXT
             );
             INSERT INTO projection_projects VALUES
               ('p-active', 'Akort', '/projects/akort', '{\"model\":\"claude-opus-4-6\"}', NULL, NULL),
               ('p-deleted', 'Old', '/projects/old', NULL, '2026-01-01', NULL),
               ('p-arch', 'Arch', '/projects/arch', NULL, NULL, '2026-01-02');
             INSERT INTO orchestration_v2_projection_threads VALUES
               ('t-top', 'p-active', 'Top Thread', 'claudeAgent', 'pt-1', '2026-01-01', '2026-01-05', NULL, NULL, '{\"lineage\":{}}'),
               ('t-sub-lineage', 'p-active', 'Child 1', 'claudeAgent', NULL, '2026-01-01', '2026-01-06', NULL, NULL, '{\"lineage\":{\"parentThreadId\":\"t-top\"}}'),
               ('t-sub-table', 'p-active', 'Child 2', 'claudeAgent', NULL, '2026-01-01', '2026-01-07', NULL, NULL, NULL),
               ('t-arch', 'p-active', 'Archived', 'claudeAgent', NULL, '2026-01-01', '2026-01-08', '2026-01-09', NULL, '{}'),
               ('t-del', 'p-active', 'Deleted', 'claudeAgent', NULL, '2026-01-01', '2026-01-08', NULL, '2026-01-09', '{}');
             INSERT INTO orchestration_v2_projection_subagents VALUES ('sub-1', 't-top', 't-sub-table');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
               ('pt-1', 't-top', 'claudeAgent', 'claude', 'inst-1', '{\"nativeThreadRef\":{\"nativeId\":\"sess-abc\"}}');
             INSERT INTO orchestration_v2_projection_messages VALUES
               ('m1', 't-top', 'user', 0, '2026-01-01', '{\"text\":\"hello top\"}'),
               ('m2', 't-sub-lineage', 'user', 0, '2026-01-01', '{\"text\":\"child 1\"}'),
               ('m3', 't-sub-table', 'user', 0, '2026-01-01', '{\"text\":\"child 2\"}'),
               ('m4', 't-arch', 'user', 0, '2026-01-01', '{\"text\":\"arch\"}'),
               ('m5', 't-del', 'user', 0, '2026-01-01', '{\"text\":\"del\"}');",
        );
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.expect("plan");
        assert_eq!(plan.projects.len(), 1);
        assert_eq!(plan.projects[0].project_key, "p-active");
        assert_eq!(
            plan.projects[0].default_model.as_deref(),
            Some("claude-opus-4-6")
        );
        assert_eq!(plan.threads.len(), 1);
        let thread = &plan.threads[0];
        assert_eq!(thread.thread_id, "t-top");
        assert_eq!(thread.source_path, "thread:t-top");
        assert_eq!(thread.provider.as_deref(), Some("claude"));
        assert_eq!(thread.native_session_id.as_deref(), Some("sess-abc"));
        assert_eq!(thread.message_count, 1);
    }

    #[test]
    fn t3_nested_mcp_transport_and_preferences_scrub_secrets() {
        let state = TempDir::new("snap-mcp-state");
        let source = TempDir::new("snap-mcp-src");
        let root = fs::canonicalize(&source.0).unwrap();
        t3_db(
            &root.join(T3_DB),
            &format!(
                "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
            ),
        );
        fs::write(
            root.join("settings.json"),
            serde_json::json!({
                "defaultModelSelection": {
                    "instanceId": "anthropic-main",
                    "model": "claude-opus-4-6",
                    "options": { "reasoningEffort": "high" }
                },
                "mcpServers": {
                    "local-tool": {
                        "enabled": true,
                        "transport": {
                            "type": "stdio",
                            "command": "npx",
                            "args": ["-y", "@acme/mcp", "--api-key", "supersecret", "--token=ghp_1234567890abcdef"],
                            "cwd": "/tmp",
                            "env": [
                                { "name": "NODE_ENV", "value": "production", "sensitive": false },
                                { "name": "LC_ALL", "value": "C.UTF-8", "sensitive": false },
                                { "name": "STRIPE_SECRET_KEY", "value": "sk-live-secret123456", "sensitive": true },
                                { "name": "CUSTOM_TOKEN", "value": "tok_secret123456", "sensitive": false }
                            ]
                        }
                    },
                    "remote-api": {
                        "enabled": false,
                        "transport": {
                            "type": "http",
                            "url": "https://user:pass123@mcp.example.com/rpc",
                            "headers": [
                                { "name": "Authorization", "value": "Bearer eyJabc.def.ghi", "sensitive": true }
                            ]
                        }
                    },
                    "legacy-flat": {
                        "command": "uvx",
                        "args": ["mcp-server"],
                        "env": {
                            "RUST_LOG": "info",
                            "API_KEY": "sk-secret12345678"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.expect("plan");
        let prefs = plan.preferences.expect("preferences");
        assert_eq!(prefs.default_provider.as_deref(), Some("anthropic-main"));
        assert_eq!(prefs.default_model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(prefs.default_effort.as_deref(), Some("high"));

        let by_key: HashMap<&str, &MigrationMcpServer> = plan
            .mcp_servers
            .iter()
            .map(|s| (s.server_key.as_str(), s))
            .collect();
        match &by_key["local-tool"].transport {
            MigrationMcpTransport::Stdio {
                command,
                args,
                cwd,
                safe_env,
            } => {
                assert_eq!(command, "npx");
                assert_eq!(cwd.as_deref(), Some("/tmp"));
                assert_eq!(args[3], REDACTED);
                assert!(!args[4].contains("ghp_"));
                assert_eq!(
                    safe_env.get("NODE_ENV").map(String::as_str),
                    Some("production")
                );
                assert_eq!(safe_env.get("LC_ALL").map(String::as_str), Some("C.UTF-8"));
                assert!(!safe_env.contains_key("STRIPE_SECRET_KEY"));
                assert!(!safe_env.contains_key("CUSTOM_TOKEN"));
            }
            other => panic!("expected stdio, got {other:?}"),
        }
        assert!(!by_key["remote-api"].enabled_in_source);
        match &by_key["remote-api"].transport {
            MigrationMcpTransport::Http { url } => {
                assert!(!url.contains("pass123"));
                assert!(url.contains("mcp.example.com/rpc"));
            }
            other => panic!("expected http, got {other:?}"),
        }
        match &by_key["legacy-flat"].transport {
            MigrationMcpTransport::Stdio { safe_env, .. } => {
                assert_eq!(safe_env.get("RUST_LOG").map(String::as_str), Some("info"));
                assert!(!safe_env.contains_key("API_KEY"));
            }
            other => panic!("expected stdio, got {other:?}"),
        }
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

    #[cfg(unix)]
    #[test]
    fn unchanged_rejects_root_swap_and_missing_db() {
        let state = TempDir::new("snap-unchanged-state");
        let parent = TempDir::new("snap-unchanged-src");
        let root = fs::canonicalize(&parent.0).unwrap().join("t3");
        fs::create_dir_all(&root).unwrap();
        t3_db(
            &root.join(T3_DB),
            &format!(
                "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
            ),
        );
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        assert!(unchanged(SourceKind::T3Code, &root, &scanned.fingerprint));

        let moved = fs::canonicalize(&parent.0).unwrap().join("moved");
        fs::rename(&root, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &root).unwrap();
        assert!(!unchanged(SourceKind::T3Code, &root, &scanned.fingerprint));
    }

    #[test]
    fn sqlite_uri_percent_encodes_reserved_chars_and_preserves_utf8() {
        let uri = t3::sqlite_uri(Path::new("/home/ümit/a%b?c#d/statev2.sqlite"), true).unwrap();
        assert_eq!(
            uri,
            "file:/home/ümit/a%25b%3Fc%23d/statev2.sqlite?mode=ro&immutable=1"
        );
        let ro = t3::sqlite_uri(Path::new("/tmp/db.sqlite"), false).unwrap();
        assert_eq!(ro, "file:/tmp/db.sqlite?mode=ro");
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
                        crate::mcp::pool::validate_transport(
                            &crate::mcp::pool::ExternalMcpTransport::StreamableHttp {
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

    #[cfg(unix)]
    #[test]
    fn t3_rejects_symlinked_wal_and_journal_sidecars() {
        let state = TempDir::new("snap-sidecar-state");
        let source = TempDir::new("snap-sidecar-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let decoy = root.join("decoy");
        fs::write(&decoy, "decoy").unwrap();

        let wal_dir = root.join("wal-symlink");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_db = wal_dir.join(T3_DB);
        {
            let conn = rusqlite::Connection::open(&wal_db).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA journal_mode = WAL;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
            ))
            .unwrap();
        }
        let _ = fs::remove_file(wal_dir.join("statev2.sqlite-wal"));
        fs::write(wal_dir.join("statev2.sqlite-shm"), "shm").unwrap();
        std::os::unix::fs::symlink(&decoy, wal_dir.join("statev2.sqlite-wal")).unwrap();
        let wal_err = scan(SourceKind::T3Code, wal_dir.to_str().unwrap(), &state.0)
            .err()
            .and_then(|r| r.code());
        assert_eq!(wal_err, Some(akort_proto::v1::IssueCode::InvalidArgument));

        let del_dir = root.join("journal-symlink");
        fs::create_dir_all(&del_dir).unwrap();
        let del_db = del_dir.join(T3_DB);
        t3_db(
            &del_db,
            &format!(
                "PRAGMA journal_mode = DELETE;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
            ),
        );
        std::os::unix::fs::symlink(&decoy, del_dir.join("statev2.sqlite-journal")).unwrap();
        let del_err = scan(SourceKind::T3Code, del_dir.to_str().unwrap(), &state.0)
            .err()
            .and_then(|r| r.code());
        assert_eq!(del_err, Some(akort_proto::v1::IssueCode::InvalidArgument));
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

    #[test]
    fn t3_preview_skips_threads_with_only_system_or_streaming_messages() {
        let state = TempDir::new("snap-sys-only-state");
        let source = TempDir::new("snap-sys-only-src");
        let root = fs::canonicalize(&source.0).unwrap();
        t3_db(
            &root.join(T3_DB),
            &format!(
                "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('only-sys'), ('only-stream'), ('real');
                 INSERT INTO projection_thread_messages VALUES ('m1', 'only-sys', 'system', 'sys only', '1');
                 INSERT INTO orchestration_v2_projection_messages VALUES
                   ('m2', 'only-stream', 'assistant', 1, '1', '{{\"text\":\"in flight\"}}'),
                   ('m3', 'real', 'user', 0, '1', '{{\"text\":\"visible\"}}');"
            ),
        );
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        let ids: Vec<String> = scanned
            .migration
            .unwrap()
            .threads
            .into_iter()
            .map(|t| t.thread_id)
            .collect();
        assert_eq!(ids, vec!["real"]);
    }
}
