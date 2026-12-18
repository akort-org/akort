// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only, denylist-gated, symlink-refusing migrators for quiesced T3 Code, Claude Code and Codex snapshots.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use akort_proto::v1::IssueCode;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::source::{
    Fingerprint, MAX_DEPTH, MAX_ENTRIES, MAX_SESSION_TURNS, Scan, ScannedItem, SessionTurn,
    SourceKind, contained_path, content_text, is_sensitive_key_name, rejected, session_turn,
};
use crate::error::{Rejection, invalid, issue, unsupported};

pub(crate) const MAX_IMPORT_ITEMS: usize = 500;
pub(crate) const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_SNAPSHOT_TURNS: usize = MAX_SESSION_TURNS;
/// Keeps every `ImportItem` row inside the client's 2 KiB `MAX_IMPORT_ITEM_ROW_BYTES` budget.
pub(crate) const MAX_ITEM_SOURCE_PATH_BYTES: usize = 1536;
/// A WAL-header database is read from a private header-patched copy, so its size is bounded.
const MAX_SNAPSHOT_DB_BYTES: u64 = 64 * 1024 * 1024;
const T3_DB: &str = "statev2.sqlite";
const REDACTED: &str = "[redacted]";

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

/// True when any component of `path` is denylisted (or not UTF-8, which cannot be checked).
pub(crate) fn is_denylisted_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => name.to_str().is_none_or(is_denylisted_name),
        _ => false,
    })
}

pub(super) fn scan(kind: SourceKind, raw: &str, state_dir: &Path) -> Result<Scan, Rejection> {
    #[cfg(test)]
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
    let path = path_string(&root)?;
    let mut out = Collector::new(path.clone());
    let version = match kind {
        SourceKind::T3Code => t3::scan(&root, meta.is_dir(), &mut out, state_dir)?,
        SourceKind::ClaudeCode => claude::scan(&root, meta.is_dir(), &mut out)?,
        SourceKind::Codex => codex::scan(&root, meta.is_dir(), &mut out)?,
        SourceKind::Repo | SourceKind::Session => return Err(invalid()),
    };
    if out.is_empty() {
        return Err(invalid());
    }
    let (items, digest) = out.finish(kind, &version);
    Ok(Scan {
        path,
        fingerprint: Fingerprint {
            dev: 0,
            ino: 0,
            mtime_ns: 0,
            size: 0,
            digest,
        },
        turns: Vec::new(),
        items,
    })
}

/// O(1) writer recheck of root shape and T3 sidecars; content is re-fenced by the admission rescan.
pub(super) fn unchanged(kind: SourceKind, path: &Path) -> bool {
    if is_denylisted_path(path) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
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
    let sidecar = |suffix: &str| {
        let mut name = db.clone().into_os_string();
        name.push(suffix);
        fs::symlink_metadata(PathBuf::from(name)).ok()
    };
    let empty_or_absent = |meta: Option<fs::Metadata>| {
        meta.is_none_or(|m| !is_link(&m) && m.is_file() && m.len() == 0)
    };
    fs::symlink_metadata(&db).is_ok_and(|m| !is_link(&m) && m.is_file())
        && empty_or_absent(sidecar("-wal"))
        && sidecar("-shm").is_none()
        && empty_or_absent(sidecar("-journal"))
}

/// A symlink, or on Windows any reparse point (junctions included).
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

/// `prefix` clipped so `prefix + suffix` fits `MAX_ITEM_SOURCE_PATH_BYTES`.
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

/// An item and a digest of the raw source bytes behind it, so edits hidden by scrubbing still move the fingerprint.
type Built = (ScannedItem, [u8; 32]);

fn built(source_path: String, turns: Vec<SessionTurn>, raw: [u8; 32]) -> Built {
    (
        ScannedItem {
            skipped: turns.is_empty(),
            source_path,
            turns,
        },
        raw,
    )
}

fn skipped(source_path: String, raw: [u8; 32]) -> Built {
    built(source_path, Vec::new(), raw)
}

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Item, preview-byte, total-turn and walk-entry caps in discovery order, with one summary item per cap hit.
struct Collector {
    root: String,
    items: Vec<Built>,
    preview_bytes: usize,
    bytes_closed: bool,
    total_turns: usize,
    turns_closed: bool,
    over_limit: usize,
    over_bytes: usize,
    over_turns: usize,
    remaining_entries: usize,
}

impl Collector {
    fn new(root: String) -> Self {
        Self {
            root,
            items: Vec::new(),
            preview_bytes: 0,
            bytes_closed: false,
            total_turns: 0,
            turns_closed: false,
            over_limit: 0,
            over_bytes: 0,
            over_turns: 0,
            remaining_entries: MAX_ENTRIES,
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.over_limit + self.over_bytes + self.over_turns == 0
    }

    /// Builds the item only while it could still be kept; an item past a cap is counted, never read.
    fn offer(&mut self, build: impl FnOnce() -> Result<Built, Rejection>) -> Result<(), Rejection> {
        if self.items.len() >= MAX_IMPORT_ITEMS {
            self.over_limit += 1;
            return Ok(());
        }
        if self.bytes_closed {
            self.over_bytes += 1;
            return Ok(());
        }
        if self.turns_closed {
            self.over_turns += 1;
            return Ok(());
        }
        let (mut item, raw) = build()?;
        if item.source_path.len() > MAX_ITEM_SOURCE_PATH_BYTES {
            item = ScannedItem {
                source_path: bounded(&item.source_path, "#skipped:path_too_long"),
                skipped: true,
                turns: Vec::new(),
            };
        }
        if !item.skipped {
            let bytes: usize = item.turns.iter().map(|turn| turn.text.len()).sum();
            if self.preview_bytes + bytes > MAX_PREVIEW_BYTES {
                self.bytes_closed = true;
                self.over_bytes += 1;
                return Ok(());
            }
            if self.total_turns + item.turns.len() > MAX_SNAPSHOT_TURNS {
                self.turns_closed = true;
                self.over_turns += 1;
                return Ok(());
            }
            self.preview_bytes += bytes;
            self.total_turns += item.turns.len();
        }
        self.items.push((item, raw));
        Ok(())
    }

    fn finish(mut self, kind: SourceKind, version: &str) -> (Vec<ScannedItem>, String) {
        for (reason, excess) in [
            ("over_limit", self.over_limit),
            ("preview_bytes_limit", self.over_bytes),
            ("turn_limit", self.over_turns),
        ] {
            if excess > 0 {
                let path = bounded(&self.root, &format!("#skipped:{reason}:{excess}"));
                self.items.push(skipped(path, [0; 32]));
            }
        }
        let mut hasher = Sha256::new();
        hasher.update(kind.as_str().as_bytes());
        hasher.update([0]);
        hasher.update(version.as_bytes());
        hasher.update([0]);
        for (item, raw) in &self.items {
            hasher.update(item.source_path.as_bytes());
            hasher.update([0, u8::from(item.skipped)]);
            hasher.update(raw);
            for turn in &item.turns {
                hasher.update([u8::from(turn.assistant), u8::from(turn.scrubbed)]);
                hasher.update((turn.text.len() as u64).to_le_bytes());
                hasher.update(turn.text.as_bytes());
            }
        }
        let digest = hex::encode(hasher.finalize());
        (
            self.items.into_iter().map(|(item, _)| item).collect(),
            digest,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Entry {
    Dir,
    File,
    Other,
}

type Entries = Vec<(String, Entry)>;

fn has(entries: &Entries, name: &str, kind: Entry) -> bool {
    entries.iter().any(|(n, k)| n == name && *k == kind)
}

/// The single gate before any open: a denylisted path is refused, every other one is recorded for tests.
fn guard(path: &Path) -> Result<(), Rejection> {
    if is_denylisted_path(path) {
        return Err(invalid());
    }
    #[cfg(test)]
    super::source::hooks::record_opened_path(path);
    Ok(())
}

enum Loaded {
    Bytes(Vec<u8>),
    TooLarge,
}

/// Reads at most `MAX_RECORD_BYTES + 1` bytes, so an oversized record is detected without being buffered.
fn load(file: fs::File) -> Result<Loaded, Rejection> {
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    Ok(if bytes.len() > MAX_RECORD_BYTES {
        Loaded::TooLarge
    } else {
        Loaded::Bytes(bytes)
    })
}

#[cfg(unix)]
mod dir {
    use std::fs;
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};

    use akort_proto::v1::IssueCode;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    use super::{Entries, Entry, guard, is_denylisted_name};
    use crate::error::{Rejection, invalid, issue};

    /// A directory reached from `/` without following a symlink; children are opened relative to its fd.
    pub(super) struct Dir {
        fd: OwnedFd,
        pub path: PathBuf,
    }

    fn kind(mode: u32) -> Entry {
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

        /// Sorted entries charged against the snapshot-wide `budget`; denylisted names are never stat'ed.
        pub(super) fn entries(&self, budget: &mut usize) -> Result<Entries, Rejection> {
            let mut out = Vec::new();
            for entry in rustix::fs::Dir::read_from(&self.fd).map_err(|_| invalid())? {
                let entry = entry.map_err(|_| invalid())?;
                let name = entry.file_name();
                if name == c"." || name == c".." {
                    continue;
                }
                *budget = budget
                    .checked_sub(1)
                    .ok_or_else(|| issue(IssueCode::SliceTooLarge))?;
                let Ok(name) = name.to_str() else {
                    continue;
                };
                if is_denylisted_name(name) {
                    continue;
                }
                let stat = rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|_| invalid())?;
                out.push((name.to_owned(), kind(stat.st_mode)));
            }
            out.sort();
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

        /// `lstat` of a child without opening it.
        pub(super) fn stat(&self, name: &str) -> Option<(Entry, u64)> {
            rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
                .ok()
                .map(|stat| (kind(stat.st_mode), stat.st_size as u64))
        }
    }

    /// The path still names the inode `file` was opened as, without a symlink in its last component.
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

    use akort_proto::v1::IssueCode;

    use super::{Entries, Entry, guard, is_denylisted_name, is_link};
    use crate::error::{Rejection, invalid, issue};

    /// Portable directory handle: links and reparse points are refused by `symlink_metadata` before every open.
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
                *budget = budget
                    .checked_sub(1)
                    .ok_or_else(|| issue(IssueCode::SliceTooLarge))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if is_denylisted_name(&name) {
                    continue;
                }
                let meta = fs::symlink_metadata(entry.path()).map_err(|_| invalid())?;
                out.push((name, kind(&meta)));
            }
            out.sort();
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

        pub(super) fn stat(&self, name: &str) -> Option<(Entry, u64)> {
            fs::symlink_metadata(self.path.join(name))
                .ok()
                .map(|meta| (kind(&meta), meta.len()))
        }
    }

    /// The path still names the file `file` was opened as, with no reparse point in its last component.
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

/// A transcript parsed from one session file; any live marker, malformed line or turn overflow skips the file.
#[derive(Default)]
struct Transcript {
    turns: Vec<SessionTurn>,
    live: bool,
    malformed: bool,
    too_many: bool,
}

type Parser = fn(&str) -> Transcript;

/// Feeds each JSON-object line to `each` until it returns `false`; returns whether any line was malformed.
fn json_lines(text: &str, mut each: impl FnMut(&Value) -> bool) -> bool {
    let mut malformed = false;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(value) if value.is_object() => {
                if !each(&value) {
                    break;
                }
            }
            _ => malformed = true,
        }
    }
    malformed
}

fn status_in(value: Option<&Value>, live: &[&str]) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|status| live.contains(&status.to_ascii_lowercase().as_str()))
}

fn is_true(value: Option<&Value>) -> bool {
    value == Some(&Value::Bool(true))
}

/// A sibling `*.lock` (or `.lock`) marks every session in that directory as still being written.
fn locked(entries: &Entries) -> bool {
    entries.iter().any(|(name, _)| name.ends_with(".lock"))
}

fn session_file(dir: &Dir, name: &str, locked: bool, parse: Parser) -> Result<Built, Rejection> {
    let path = path_string(&dir.path.join(name))?;
    if locked {
        return Ok(skipped(path, digest_of(b"locked")));
    }
    let bytes = match load(dir.open_file(name)?)? {
        Loaded::TooLarge => {
            return Ok(skipped(
                format!("{path}#skipped:record_too_large"),
                digest_of(b"too_large"),
            ));
        }
        Loaded::Bytes(bytes) => bytes,
    };
    let raw = digest_of(&bytes);
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(skipped(path, raw));
    };
    let transcript = parse(text);
    if transcript.too_many {
        return Ok(skipped(format!("{path}#skipped:too_many_turns"), raw));
    }
    if transcript.live || transcript.malformed {
        return Ok(skipped(path, raw));
    }
    Ok(built(path, transcript.turns, raw))
}

fn sessions_in(
    dir: &Dir,
    entries: &Entries,
    out: &mut Collector,
    parse: Parser,
) -> Result<(), Rejection> {
    let locked = locked(entries);
    for (name, kind) in entries {
        if *kind == Entry::File && name.ends_with(".jsonl") {
            out.offer(|| session_file(dir, name, locked, parse))?;
        }
    }
    Ok(())
}

fn single_session(root: &Path, out: &mut Collector, parse: Parser) -> Result<(), Rejection> {
    let (parent, name) = split(root)?;
    let dir = Dir::open(parent)?;
    let locked = locked(&dir.entries(&mut out.remaining_entries)?);
    out.offer(|| session_file(&dir, name, locked, parse))
}

const MCP_FIELDS: [&str; 6] = ["command", "args", "url", "type", "transport", "cwd"];

/// Redacts the value after a sensitive flag (`--token x`); `--token=x` is left to the text scrubber.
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

/// An inert, disabled MCP definition keeping only allowlisted launch fields (no env, headers or tokens).
fn mcp_item(config: &str, name: &str, def: &Value) -> Built {
    let mut meta = Map::new();
    meta.insert("kind".into(), Value::from("mcp_server"));
    meta.insert("name".into(), Value::from(name));
    if let Some(def) = def.as_object() {
        for field in MCP_FIELDS {
            match def.get(field) {
                Some(Value::String(text)) => {
                    meta.insert(field.into(), Value::from(text.as_str()));
                }
                Some(Value::Array(args)) if field == "args" => {
                    meta.insert(field.into(), Value::Array(redact_flag_values(args)));
                }
                _ => {}
            }
        }
    }
    meta.insert("enabled".into(), Value::Bool(false));
    meta.insert("disabled".into(), Value::Bool(true));
    meta.insert("inert".into(), Value::Bool(true));
    let raw = digest_of(&serde_json::to_vec(def).unwrap_or_default());
    let turns = session_turn(false, &Value::Object(meta).to_string())
        .into_iter()
        .collect();
    built(format!("{config}#mcp:{name}"), turns, raw)
}

type Servers = BTreeMap<String, Value>;

fn add_servers(servers: &mut Servers, prefix: &str, map: Option<&Value>) {
    for (name, def) in map.and_then(Value::as_object).into_iter().flatten() {
        servers.insert(format!("{prefix}{name}"), def.clone());
    }
}

fn config_file(
    dir: &Dir,
    name: &str,
    out: &mut Collector,
    servers: impl FnOnce(&[u8]) -> Option<Servers>,
) -> Result<(), Rejection> {
    let path = path_string(&dir.path.join(name))?;
    let bytes = match load(dir.open_file(name)?)? {
        Loaded::TooLarge => {
            let path = format!("{path}#skipped:record_too_large");
            return out.offer(|| Ok(skipped(path, digest_of(b"too_large"))));
        }
        Loaded::Bytes(bytes) => bytes,
    };
    match servers(&bytes) {
        None => out.offer(|| Ok(skipped(path.clone(), digest_of(&bytes)))),
        Some(servers) => {
            for (server, def) in &servers {
                out.offer(|| Ok(mcp_item(&path, server, def)))?;
            }
            Ok(())
        }
    }
}

mod claude {
    use super::*;

    const LIVE: [&str; 4] = ["running", "in_progress", "executing", "streaming"];

    pub(super) fn scan(
        root: &Path,
        is_dir: bool,
        out: &mut Collector,
    ) -> Result<String, Rejection> {
        if !is_dir {
            single_session(root, out, transcript)?;
            return Ok(VERSION.into());
        }
        let dir = Dir::open(root)?;
        let entries = dir.entries(&mut out.remaining_entries)?;
        for config in [".claude.json", "settings.json"] {
            if has(&entries, config, Entry::File) {
                config_file(&dir, config, out, servers)?;
            }
        }
        sessions_in(&dir, &entries, out, transcript)?;
        if has(&entries, "projects", Entry::Dir) {
            let projects = dir.child("projects")?;
            for (name, kind) in projects.entries(&mut out.remaining_entries)? {
                if kind == Entry::Dir {
                    let project = projects.child(&name)?;
                    let entries = project.entries(&mut out.remaining_entries)?;
                    sessions_in(&project, &entries, out, transcript)?;
                }
            }
        }
        Ok(VERSION.into())
    }

    const VERSION: &str = "claude_code.jsonl.v1";

    fn servers(bytes: &[u8]) -> Option<Servers> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let mut servers = Servers::new();
        add_servers(&mut servers, "", value.get("mcpServers"));
        for (project, config) in value
            .get("projects")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            add_servers(
                &mut servers,
                &format!("{project}:"),
                config.get("mcpServers"),
            );
        }
        Some(servers)
    }

    fn transcript(text: &str) -> Transcript {
        let mut out = Transcript::default();
        out.malformed = json_lines(text, |value| {
            let message = value
                .get("message")
                .filter(|message| message.is_object())
                .unwrap_or(value);
            if status_in(value.get("status"), &LIVE)
                || status_in(message.get("status"), &LIVE)
                || is_true(value.get("isLive"))
                || is_true(value.get("inProgress"))
            {
                out.live = true;
            }
            let role = message
                .get("role")
                .or_else(|| value.get("type"))
                .and_then(Value::as_str);
            let assistant = match role {
                Some("user") => false,
                Some("assistant") => true,
                _ => return true,
            };
            let text = content_text(message.get("content"));
            out.turns.extend(session_turn(assistant, &text));
            out.too_many = out.turns.len() > MAX_SESSION_TURNS;
            !out.too_many
        });
        out
    }
}

mod codex {
    use super::*;

    const VERSION: &str = "codex.rollout.v1";
    const META_LIVE: [&str; 4] = ["running", "active", "executing", "in_progress"];
    const ITEM_LIVE: [&str; 4] = ["in_progress", "running", "executing", "incomplete"];

    pub(super) fn scan(
        root: &Path,
        is_dir: bool,
        out: &mut Collector,
    ) -> Result<String, Rejection> {
        if !is_dir {
            single_session(root, out, transcript)?;
            return Ok(VERSION.into());
        }
        let dir = Dir::open(root)?;
        let entries = dir.entries(&mut out.remaining_entries)?;
        if has(&entries, "config.toml", Entry::File) {
            config_file(&dir, "config.toml", out, |bytes| {
                std::str::from_utf8(bytes).ok().map(toml_mcp_servers)
            })?;
        }
        sessions_in(&dir, &entries, out, transcript)?;
        if has(&entries, "sessions", Entry::Dir) {
            walk(&dir.child("sessions")?, out, 1)?;
        }
        Ok(VERSION.into())
    }

    fn walk(dir: &Dir, out: &mut Collector, depth: usize) -> Result<(), Rejection> {
        let entries = dir.entries(&mut out.remaining_entries)?;
        sessions_in(dir, &entries, out, transcript)?;
        for (name, kind) in &entries {
            if *kind == Entry::Dir {
                if depth + 1 > MAX_DEPTH {
                    return Err(issue(IssueCode::SliceTooLarge));
                }
                walk(&dir.child(name)?, out, depth + 1)?;
            }
        }
        Ok(())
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

    fn role(value: &Value) -> Option<bool> {
        match value.get("role").and_then(Value::as_str) {
            Some("user") => Some(false),
            Some("assistant") => Some(true),
            _ => None,
        }
    }

    /// Rollouts duplicate messages as `response_item` and `event_msg`; an unmatched task start means executing.
    fn transcript(text: &str) -> Transcript {
        let mut out = Transcript::default();
        let (mut responses, mut legacy, mut events) = (Vec::new(), Vec::new(), Vec::new());
        let mut open_tasks = 0usize;
        out.malformed = json_lines(text, |value| {
            let payload = value.get("payload").unwrap_or(&Value::Null);
            match value.get("type").and_then(Value::as_str) {
                Some("session_meta") => {
                    if status_in(payload.get("status"), &META_LIVE)
                        || status_in(value.get("status"), &META_LIVE)
                    {
                        out.live = true;
                    }
                }
                Some("response_item") => {
                    if status_in(payload.get("status"), &ITEM_LIVE) {
                        out.live = true;
                    }
                    if payload.get("type").and_then(Value::as_str) != Some("message") {
                        return true;
                    }
                    if let Some(assistant) = role(payload) {
                        responses.extend(session_turn(assistant, &text_of(payload.get("content"))));
                    }
                }
                Some("event_msg") => match payload.get("type").and_then(Value::as_str) {
                    Some(kind @ ("user_message" | "agent_message")) => {
                        let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
                        events.extend(session_turn(kind == "agent_message", message));
                    }
                    Some("task_started" | "turn_started") => open_tasks += 1,
                    Some("task_complete" | "turn_complete" | "turn_aborted") => {
                        open_tasks = open_tasks.saturating_sub(1);
                    }
                    _ => {}
                },
                None | Some("message") => {
                    let state = value.get("record_type").and_then(Value::as_str) == Some("state");
                    if (state && status_in(value.get("status"), &META_LIVE))
                        || status_in(value.get("status"), &ITEM_LIVE)
                    {
                        out.live = true;
                    }
                    if let Some(assistant) = role(value) {
                        legacy.extend(session_turn(assistant, &text_of(value.get("content"))));
                    }
                }
                Some(_) => {}
            }
            out.too_many = [&responses, &legacy, &events]
                .iter()
                .any(|turns| turns.len() > MAX_SESSION_TURNS);
            !out.too_many
        });
        out.live |= open_tasks > 0;
        out.turns = [responses, legacy, events]
            .into_iter()
            .find(|turns| !turns.is_empty())
            .unwrap_or_default();
        out
    }

    /// Bounded `[mcp_servers.<name>]` reader keeping only allowlisted string/array keys.
    pub(super) fn toml_mcp_servers(text: &str) -> Servers {
        let mut servers = Servers::new();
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
            if current.is_some() && !balanced(line) {
                pending = line.to_owned();
                continue;
            }
            assign(&mut servers, current.as_deref(), line);
        }
        servers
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

    /// Dotted TOML key of bare, `"basic"` or `'literal'` segments.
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

    /// Index of the unescaped closing `quote` in a string body.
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

    /// A string, or an array of strings; anything else (inline tables, numbers) is dropped.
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

    /// The line without a trailing `# comment` outside quotes.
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

    /// True when every `[` outside quotes is closed, so a multi-line array is read whole.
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
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;

    use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

    use super::*;

    const TABLES: [&str; 9] = [
        "projection_projects",
        "projection_threads",
        "orchestration_v2_projection_threads",
        "projection_thread_messages",
        "orchestration_v2_projection_messages",
        "projection_thread_sessions",
        "projection_turns",
        "orchestration_v2_projection_runs",
        "orchestration_v2_projection_provider_sessions",
    ];
    const SESSION_LIVE: &[&str] = &[
        "running",
        "active",
        "starting",
        "executing",
        "in_progress",
        "busy",
        "streaming",
    ];
    const TURN_LIVE: &[&str] = &[
        "running",
        "pending",
        "executing",
        "in_progress",
        "streaming",
        "queued",
        "active",
    ];
    const RUN_LIVE: &[&str] = &[
        "running",
        "pending",
        "queued",
        "starting",
        "executing",
        "in_progress",
        "active",
    ];
    const PROVIDER_LIVE: &[&str] = &["running", "active", "starting", "executing", "busy"];
    const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

    fn sql_failed<E>(_: E) -> Rejection {
        invalid()
    }

    /// `statev2.sqlite` or its snapshot dir; refused unless quiesced (no `-shm`, empty `-wal`/`-journal`).
    pub(super) fn scan(
        root: &Path,
        is_dir: bool,
        out: &mut Collector,
        state_dir: &Path,
    ) -> Result<String, Rejection> {
        let (dir, db_name) = if is_dir {
            (Dir::open(root)?, T3_DB)
        } else {
            let (parent, name) = split(root)?;
            (Dir::open(parent)?, name)
        };
        let db_path = dir.path.join(db_name);
        quiesced(&dir, db_name)?;
        let mut file = dir.open_file(db_name)?;
        let header = header_of(&mut file)?;
        if &header[..16] != SQLITE_MAGIC || write_locked(&file) {
            return Err(invalid());
        }
        let copy = match (header[18], header[19]) {
            (1, 1) => None,
            (2, 2) => Some(PrivateCopy::new(&mut file, &header, state_dir)?),
            _ => return Err(invalid()),
        };
        let direct = copy.is_none();
        let version = {
            if direct && !same_file(&file, &db_path) {
                return Err(invalid());
            }
            #[cfg(test)]
            super::super::source::hooks::before_open();
            let conn = open_read_only(copy.as_ref().map_or(db_path.as_path(), |c| &c.path))?;
            if direct && !same_file(&file, &db_path) {
                return Err(invalid());
            }
            read(&conn, &path_string(&db_path)?, out)?
        };
        drop(copy);
        if (direct && !same_file(&file, &db_path)) || write_locked(&file) {
            return Err(invalid());
        }
        quiesced(&dir, db_name)?;
        if is_dir {
            for config in ["mcp.json", "settings.json"] {
                if dir
                    .stat(config)
                    .is_some_and(|(kind, _)| kind == Entry::File)
                {
                    config_file(&dir, config, out, servers)?;
                }
            }
        }
        Ok(version)
    }

    fn header_of(file: &mut fs::File) -> Result<[u8; 100], Rejection> {
        let mut header = [0u8; 100];
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_exact(&mut header))
            .map_err(|_| invalid())?;
        Ok(header)
    }

    /// Header fields any committed write changes: change counter, page count and version-valid-for.
    fn write_stamp(header: &[u8; 100]) -> [u8; 12] {
        let mut stamp = [0u8; 12];
        stamp[..8].copy_from_slice(&header[24..32]);
        stamp[8..].copy_from_slice(&header[92..96]);
        stamp
    }

    /// Any RESERVED/PENDING/EXCLUSIVE holder; `F_OFD_GETLK` only queries, so no in-process SQLite lock is dropped.
    #[cfg(all(
        target_os = "linux",
        any(target_env = "gnu", target_env = "musl"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn write_locked(file: &fs::File) -> bool {
        use std::os::fd::AsRawFd;

        use nix::fcntl::{FcntlArg, fcntl};
        use nix::libc;

        const PENDING_BYTE: libc::off_t = 0x4000_0000;
        let mut lock = libc::flock {
            l_type: libc::F_RDLCK as _,
            l_whence: libc::SEEK_SET as _,
            l_start: PENDING_BYTE,
            l_len: 512,
            l_pid: 0,
        };
        match fcntl(file.as_raw_fd(), FcntlArg::F_OFD_GETLK(&mut lock)) {
            Ok(_) => lock.l_type != libc::F_UNLCK as libc::c_short,
            Err(_) => true,
        }
    }

    /// Elsewhere a held lock surfaces as `SQLITE_BUSY` on the direct read (`busy_timeout = 0`).
    #[cfg(not(all(
        target_os = "linux",
        any(target_env = "gnu", target_env = "musl"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    fn write_locked(_file: &fs::File) -> bool {
        false
    }

    fn quiesced(dir: &Dir, db: &str) -> Result<(), Rejection> {
        let dirty = |suffix: &str| {
            dir.stat(&format!("{db}{suffix}"))
                .is_some_and(|(kind, len)| kind != Entry::File || len > 0)
        };
        if dirty("-wal") || dirty("-journal") || dir.stat(&format!("{db}-shm")).is_some() {
            return Err(invalid());
        }
        Ok(())
    }

    /// Private rollback-header copy of a WAL-header db, so SQLite never creates sidecars beside the source.
    struct PrivateCopy {
        path: PathBuf,
    }

    impl PrivateCopy {
        /// Refuses a source whose length or write stamp moved during the copy, or that a writer locked.
        fn new(
            source: &mut fs::File,
            header: &[u8; 100],
            state_dir: &Path,
        ) -> Result<Self, Rejection> {
            let len = source.metadata().map_err(|_| invalid())?.len();
            if len > MAX_SNAPSHOT_DB_BYTES {
                return Err(issue(IssueCode::SliceTooLarge));
            }
            let path = state_dir.join(format!(".import-snapshot-{}.sqlite", uuid::Uuid::now_v7()));
            let mut options = fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut out = options.open(&path).map_err(|_| unsupported())?;
            let copy = Self { path };
            source.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
            let copied = std::io::copy(
                &mut Read::take(&mut *source, MAX_SNAPSHOT_DB_BYTES + 1),
                &mut out,
            )
            .map_err(|_| invalid())?;
            let after = header_of(source)?;
            let copied_header = header_of(&mut out)?;
            let stamp = write_stamp(header);
            if copied != len
                || source.metadata().map_err(|_| invalid())?.len() != len
                || write_stamp(&after) != stamp
                || write_stamp(&copied_header) != stamp
                || write_locked(source)
            {
                return Err(invalid());
            }
            out.seek(SeekFrom::Start(18))
                .and_then(|_| out.write_all(&[1, 1]))
                .map_err(|_| unsupported())?;
            Ok(copy)
        }
    }

    impl Drop for PrivateCopy {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn open_read_only(path: &Path) -> Result<Connection, Rejection> {
        #[cfg(test)]
        super::super::source::hooks::record_opened_path(path);
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql_failed)?;
        conn.busy_timeout(Duration::ZERO).map_err(sql_failed)?;
        conn.pragma_update(None, "query_only", true)
            .map_err(sql_failed)?;
        Ok(conn)
    }

    fn servers(bytes: &[u8]) -> Option<Servers> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let mut servers = Servers::new();
        add_servers(&mut servers, "", value.get("mcpServers"));
        add_servers(
            &mut servers,
            "",
            value.get("mcp").and_then(|mcp| mcp.get("servers")),
        );
        add_servers(&mut servers, "", value.get("mcp.servers"));
        add_servers(&mut servers, "", value.get("servers"));
        Some(servers)
    }

    /// Present projection tables and their columns, read from `sqlite_master` and `PRAGMA table_info`.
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

        fn has(&self, table: &str, column: &str) -> bool {
            self.0
                .get(table)
                .is_some_and(|columns| columns.contains(column))
        }

        /// `CAST(column AS TEXT)` when present, else `NULL`; column names are compile-time constants.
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

    fn read(conn: &Connection, db: &str, out: &mut Collector) -> Result<String, Rejection> {
        let tx =
            Transaction::new_unchecked(conn, TransactionBehavior::Deferred).map_err(sql_failed)?;
        let schema = Schema::load(&tx)?;
        if schema.0.is_empty() {
            return Err(invalid());
        }
        let version = version(&tx, &schema)?;
        for (thread, deleted) in threads(&tx, &schema)? {
            out.offer(|| thread_item(&tx, &schema, db, &thread, deleted))?;
        }
        Ok(version)
    }

    /// Every thread id with whether any projection marks it deleted; message-only schemas list message threads.
    fn threads(sql: &Connection, schema: &Schema) -> Result<BTreeMap<String, bool>, Rejection> {
        let mut threads = BTreeMap::new();
        for table in ["projection_threads", "orchestration_v2_projection_threads"] {
            if !schema.has(table, "thread_id") {
                continue;
            }
            let query = format!(
                "SELECT CAST(thread_id AS TEXT), {} FROM \"{table}\" WHERE thread_id IS NOT NULL",
                schema.text(table, "deleted_at")
            );
            let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(sql_failed)?;
            for row in rows {
                let (thread, deleted_at) = row.map_err(sql_failed)?;
                let deleted = deleted_at.is_some_and(|at| !at.trim().is_empty());
                *threads.entry(thread).or_insert(false) |= deleted;
            }
        }
        if threads.is_empty() {
            for table in [
                "projection_thread_messages",
                "orchestration_v2_projection_messages",
            ] {
                if !schema.has(table, "thread_id") {
                    continue;
                }
                let query = format!(
                    "SELECT DISTINCT CAST(thread_id AS TEXT) FROM \"{table}\" WHERE thread_id IS NOT NULL"
                );
                let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(sql_failed)?;
                for thread in rows {
                    threads.insert(thread.map_err(sql_failed)?, false);
                }
            }
        }
        Ok(threads)
    }

    fn in_list(values: &[&str]) -> String {
        values
            .iter()
            .map(|value| format!("'{value}'"))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn exists(
        sql: &Connection,
        table: &str,
        condition: &str,
        thread: &str,
    ) -> Result<bool, Rejection> {
        let query = format!(
            "SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE CAST(thread_id AS TEXT) = ?1 AND ({condition}))"
        );
        sql.query_row(&query, [thread], |row| row.get(0))
            .map_err(sql_failed)
    }

    /// Any running/active session, turn, run or provider session, or a still-streaming message.
    fn live(sql: &Connection, schema: &Schema, thread: &str) -> Result<bool, Rejection> {
        let status = |table: &str, column: &str, values: &[&str]| {
            schema
                .has(table, column)
                .then(|| format!("lower(CAST(\"{column}\" AS TEXT)) IN ({})", in_list(values)))
        };
        let flag = |table: &str, column: &str| {
            schema
                .has(table, column)
                .then(|| format!("COALESCE(\"{column}\", 0) <> 0"))
        };
        let active_turn = schema
            .has("projection_thread_sessions", "active_turn_id")
            .then(|| "COALESCE(CAST(active_turn_id AS TEXT), '') <> ''".to_owned());
        let checks = [
            (
                "projection_thread_sessions",
                status("projection_thread_sessions", "status", SESSION_LIVE),
            ),
            ("projection_thread_sessions", active_turn),
            (
                "projection_turns",
                status("projection_turns", "state", TURN_LIVE),
            ),
            (
                "orchestration_v2_projection_runs",
                status("orchestration_v2_projection_runs", "status", RUN_LIVE),
            ),
            (
                "orchestration_v2_projection_provider_sessions",
                status(
                    "orchestration_v2_projection_provider_sessions",
                    "status",
                    PROVIDER_LIVE,
                ),
            ),
            (
                "projection_thread_messages",
                flag("projection_thread_messages", "is_streaming"),
            ),
            (
                "orchestration_v2_projection_messages",
                flag("orchestration_v2_projection_messages", "streaming"),
            ),
        ];
        for (table, condition) in checks {
            if let Some(condition) = condition
                && schema.has(table, "thread_id")
                && exists(sql, table, &condition, thread)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    struct Message {
        created_at: String,
        message_id: String,
        turn: SessionTurn,
    }

    enum Messages {
        Read(Vec<Message>, [u8; 32]),
        TooLarge,
        TooManyTurns,
        Malformed,
    }

    /// Both projections' messages in `created_at, message_id` order, stopping past the preview budget.
    fn messages(sql: &Connection, schema: &Schema, thread: &str) -> Result<Messages, Rejection> {
        let mut all = Vec::new();
        let mut raw = Sha256::new();
        let mut bytes = 0usize;
        'tables: for (table, body, payload) in [
            ("projection_thread_messages", "text", false),
            ("orchestration_v2_projection_messages", "payload_json", true),
        ] {
            if !(schema.has(table, "thread_id")
                && schema.has(table, "role")
                && schema.has(table, body))
            {
                continue;
            }
            let order = if schema.has(table, "created_at") {
                "created_at ASC, "
            } else {
                ""
            };
            let order = if schema.has(table, "message_id") {
                format!("{order}message_id ASC")
            } else {
                format!("{order}rowid ASC")
            };
            let query = format!(
                "SELECT {id}, CAST(role AS TEXT), {created},
                        CASE WHEN length(CAST(\"{body}\" AS BLOB)) > {max} THEN NULL ELSE CAST(\"{body}\" AS TEXT) END,
                        length(CAST(\"{body}\" AS BLOB))
                 FROM \"{table}\" WHERE CAST(thread_id AS TEXT) = ?1 ORDER BY {order}",
                id = schema.text(table, "message_id"),
                created = schema.text(table, "created_at"),
                max = MAX_RECORD_BYTES,
            );
            let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
            let mut rows = stmt.query([thread]).map_err(sql_failed)?;
            while let Some(row) = rows.next().map_err(sql_failed)? {
                let message_id: Option<String> = row.get(0).map_err(sql_failed)?;
                let role: Option<String> = row.get(1).map_err(sql_failed)?;
                let created_at: Option<String> = row.get(2).map_err(sql_failed)?;
                let content: Option<String> = row.get(3).map_err(sql_failed)?;
                let length: Option<i64> = row.get(4).map_err(sql_failed)?;
                if length.is_some_and(|len| len > MAX_RECORD_BYTES as i64) {
                    return Ok(Messages::TooLarge);
                }
                let content = content.unwrap_or_default();
                let (message_id, role, created_at) = (
                    message_id.unwrap_or_default(),
                    role.unwrap_or_default(),
                    created_at.unwrap_or_default(),
                );
                for part in [&message_id, &role, &created_at, &content] {
                    raw.update((part.len() as u64).to_le_bytes());
                    raw.update(part.as_bytes());
                }
                let text = if payload {
                    match serde_json::from_str::<Value>(&content) {
                        Ok(Value::Object(map)) => map
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        _ => return Ok(Messages::Malformed),
                    }
                } else {
                    content
                };
                let turn = match role.as_str() {
                    "user" => session_turn(false, &text),
                    "assistant" => session_turn(true, &text),
                    _ => None,
                };
                let Some(turn) = turn else {
                    continue;
                };
                if all.len() == MAX_SESSION_TURNS {
                    return Ok(Messages::TooManyTurns);
                }
                bytes += turn.text.len();
                all.push(Message {
                    created_at,
                    message_id,
                    turn,
                });
                if bytes > MAX_PREVIEW_BYTES {
                    break 'tables;
                }
            }
        }
        all.sort_by(|a, b| (&a.created_at, &a.message_id).cmp(&(&b.created_at, &b.message_id)));
        Ok(Messages::Read(all, raw.finalize().into()))
    }

    fn thread_item(
        sql: &Connection,
        schema: &Schema,
        db: &str,
        thread: &str,
        deleted: bool,
    ) -> Result<Built, Rejection> {
        let path = format!("{db}#thread:{thread}");
        if deleted {
            return Ok(skipped(path, digest_of(b"deleted")));
        }
        if live(sql, schema, thread)? {
            return Ok(skipped(path, digest_of(b"live")));
        }
        match messages(sql, schema, thread)? {
            Messages::TooLarge => Ok(skipped(
                format!("{path}#skipped:record_too_large"),
                digest_of(b"too_large"),
            )),
            Messages::TooManyTurns => Ok(skipped(
                format!("{path}#skipped:too_many_turns"),
                digest_of(b"too_many_turns"),
            )),
            Messages::Malformed => Ok(skipped(path, digest_of(b"malformed"))),
            Messages::Read(messages, raw) => Ok(built(
                path,
                messages.into_iter().map(|m| m.turn).collect(),
                raw,
            )),
        }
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

    /// `base` joined with each `/`-separated segment of `rel`, so expected paths use the platform separator.
    fn under(base: &str, rel: &str) -> String {
        rel.split('/')
            .fold(std::path::PathBuf::from(base), |path, segment| {
                path.join(segment)
            })
            .to_string_lossy()
            .into_owned()
    }

    fn claude_line(text: &str) -> String {
        format!("{}\n", serde_json::json!({"role": "user", "content": text}))
    }

    #[cfg(unix)]
    #[test]
    fn items_after_the_preview_byte_cap_closes_are_counted_and_never_opened() {
        let state = TempDir::new("snap-bytes-state");
        let source = TempDir::new("snap-bytes-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let chunk = "lorem ipsum ".repeat(65536 / 12);
        let wide: String = (0..15).map(|_| claude_line(&chunk)).collect();
        for n in 0..3 {
            fs::write(root.join(format!("w{n}.jsonl")), &wide).unwrap();
        }
        fs::write(root.join("w3.jsonl"), claude_line("small")).unwrap();
        let scanned = scan(SourceKind::ClaudeCode, root.to_str().unwrap(), &state.0).unwrap();
        let paths: Vec<_> = scanned
            .items
            .iter()
            .map(|i| i.source_path.clone())
            .collect();
        let root_s = root.to_str().unwrap();
        assert_eq!(
            paths,
            vec![
                under(root_s, "w0.jsonl"),
                under(root_s, "w1.jsonl"),
                format!("{root_s}#skipped:preview_bytes_limit:2"),
            ]
        );
        let opened = super::super::source::hooks::opened_paths();
        assert!(
            opened.contains(&root.join("w2.jsonl")),
            "w2 closes the budget"
        );
        assert!(
            !opened.contains(&root.join("w3.jsonl")),
            "an item past the closed byte cap was opened"
        );
    }

    #[test]
    fn the_walk_entry_budget_is_cumulative_across_directories() {
        let state = TempDir::new("snap-entries-state");
        let source = TempDir::new("snap-entries-src");
        let root = fs::canonicalize(&source.0).unwrap();
        for dir in ["a", "b"] {
            let dir = root.join("sessions").join(dir);
            fs::create_dir_all(&dir).unwrap();
            for n in 0..(MAX_ENTRIES / 2 + 1) {
                fs::write(dir.join(format!("f{n}")), "").unwrap();
            }
        }
        let scanned = scan(SourceKind::Codex, root.to_str().unwrap(), &state.0);
        assert_eq!(
            scanned.err().and_then(|rejection| rejection.code()),
            Some(IssueCode::SliceTooLarge),
            "two directories each under MAX_ENTRIES still exhaust one snapshot budget"
        );
    }

    #[test]
    fn turn_caps_skip_oversized_items_and_bound_the_snapshot_total() {
        let state = TempDir::new("snap-turns-state");
        let source = TempDir::new("snap-turns-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let many: String = (0..=MAX_SESSION_TURNS)
            .map(|n| claude_line(&format!("t{n}")))
            .collect();
        fs::write(root.join("a.jsonl"), many).unwrap();
        let some: String = (0..2_000).map(|n| claude_line(&format!("s{n}"))).collect();
        for name in ["b.jsonl", "c.jsonl", "d.jsonl"] {
            fs::write(root.join(name), &some).unwrap();
        }
        let scanned = scan(SourceKind::ClaudeCode, root.to_str().unwrap(), &state.0).unwrap();
        let root_s = root.to_str().unwrap();
        let summary: Vec<_> = scanned
            .items
            .iter()
            .map(|i| (i.source_path.clone(), i.skipped, i.turns.len()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    format!("{}#skipped:too_many_turns", under(root_s, "a.jsonl")),
                    true,
                    0
                ),
                (under(root_s, "b.jsonl"), false, 2_000),
                (under(root_s, "c.jsonl"), false, 2_000),
                (format!("{root_s}#skipped:turn_limit:1"), true, 0),
            ]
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
    fn t3_threads_with_too_many_turns_or_malformed_payloads_are_skipped() {
        let state = TempDir::new("snap-t3-state");
        let source = TempDir::new("snap-t3-src");
        let root = fs::canonicalize(&source.0).unwrap();
        let db = root.join(T3_DB);
        t3_db(
            &db,
            &format!(
                "{T3_BASE}
                INSERT INTO projection_threads VALUES ('big'), ('bad'), ('ok'), ('sys');
                WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {MAX_SESSION_TURNS})
                  INSERT INTO projection_thread_messages SELECT 'b' || i, 'big', 'user', 'q' || i, printf('%06d', i) FROM n;
                WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
                  INSERT INTO projection_thread_messages SELECT 's' || i, 'sys', 'system', 'tool output', i FROM n;
                INSERT INTO projection_thread_messages VALUES ('s-last', 'sys', 'user', 'kept', 'z');
                INSERT INTO orchestration_v2_projection_messages VALUES
                  ('x1', 'bad', 'user', 0, '1', 'not json'),
                  ('x2', 'ok', 'user', 0, '1', '{{\"text\":\"fine\"}}');"
            ),
        );
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        let db_s = db.to_str().unwrap();
        let summary: Vec<_> = scanned
            .items
            .iter()
            .map(|i| (i.source_path.clone(), i.skipped, i.turns.len()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (format!("{db_s}#thread:bad"), true, 0),
                (format!("{db_s}#thread:big#skipped:too_many_turns"), true, 0),
                (format!("{db_s}#thread:ok"), false, 1),
                (format!("{db_s}#thread:sys"), false, 1),
            ],
            "system rows are never buffered as turns, so 20k of them do not trip the turn cap"
        );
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
        let leaked = scanned.as_ref().is_ok_and(|scan| {
            scan.items
                .iter()
                .flat_map(|i| &i.turns)
                .any(|t| t.text.contains("secret"))
        });
        assert!(!leaked, "the swapped-in database was read");
        assert!(
            scanned.is_err(),
            "a database replaced after its checks is refused"
        );
    }

    #[test]
    fn source_paths_past_the_row_budget_become_bounded_skipped_markers() {
        let long = format!("/x/{}", "é".repeat(1_000));
        let clipped = bounded(&long, "#skipped:path_too_long");
        assert!(clipped.len() <= MAX_ITEM_SOURCE_PATH_BYTES);
        assert!(clipped.ends_with("#skipped:path_too_long"));
        let mut out = Collector::new("/root".into());
        out.offer(|| {
            Ok(built(
                long.clone(),
                vec![session_turn(false, "hi").unwrap()],
                [0; 32],
            ))
        })
        .unwrap();
        let (items, _) = out.finish(SourceKind::Codex, "v");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].source_path, clipped);
        assert!(items[0].skipped && items[0].turns.is_empty());
    }
}
