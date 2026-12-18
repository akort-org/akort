use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};

use super::world::{Row, World, ref_id, ref_rev, ts};
use super::{Committed, Ctx, Rejection, Shared, issue, revision_conflict};
use crate::v1::event::Change;
use crate::{ClientError, v1};

type R<T> = Result<T, ClientError>;

const UI_GLOBS: &[&str] = &[
    "**/*.tsx",
    "**/*.jsx",
    "**/*.vue",
    "**/*.svelte",
    "**/*.css",
    "**/*.scss",
    "**/*.html",
    "**/*.akort.design.json",
    "**/ui/**",
    "**/components/**",
];
const OWNER_PRINCIPAL: &str = "owner";
const MAX_WAIVER_REASON_BYTES: usize = 1024;
const MANIFESTS: &str = "imports";
const ITEMS: &str = "import_items";
const PROJECTS: &str = "projects";
const THREADS: &str = "threads";
const TRANSCRIPT: &str = "transcript";
const REPO_BINDING_KIND: &str = "repo_binding";
const IMPORT_THREAD_PREFIX: &str = "import-";
const IMPORT_AUTHOR_PREFIX: &str = "import:v1:";

/// A simulated `*.akort.design.json` on disk.
#[derive(Debug, Clone)]
pub(crate) struct DesignFile {
    pub content_digest: String,
    pub valid_json: bool,
}

/// A simulated import source as the admission scan would read it; `item_ids` are a session's already-scrubbed turns.
#[derive(Debug, Clone)]
pub(crate) struct ImportSource {
    pub fingerprint: String,
    pub item_ids: Vec<String>,
}

/// One session turn as the daemon's `parse_session` keeps it.
#[derive(Clone)]
struct SessionTurn {
    assistant: bool,
    text: String,
}

/// One scanned snapshot item as the daemon's `ScannedItem`.
#[derive(Clone)]
struct ScanItem {
    source_path: String,
    skipped: bool,
    turns: Vec<SessionTurn>,
}

const MAX_SESSION_TURNS: usize = 5_000;
const MAX_TURN_BYTES: usize = 64 * 1024;
const MAX_IMPORT_ITEMS: usize = 500;
const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
const MAX_SNAPSHOT_TURNS: usize = MAX_SESSION_TURNS;
const MAX_ITEM_SOURCE_PATH_BYTES: usize = 1536;

/// The daemon's `snapshots::bounded`: `prefix` clipped so `prefix + suffix` fits the item path budget.
fn bounded(prefix: &str, suffix: &str) -> String {
    let mut end = prefix
        .len()
        .min(MAX_ITEM_SOURCE_PATH_BYTES.saturating_sub(suffix.len()));
    while !prefix.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &prefix[..end])
}

fn clip_turn(text: &str) -> String {
    let mut end = text.len().min(MAX_TURN_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The daemon's `snapshots::is_denylisted_name`: credential-bearing names are never opened.
fn is_denylisted_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "secrets" | ".credentials.json" | "auth.json" | ".env"
    ) || lower.starts_with(".env.")
        || std::path::Path::new(&lower)
            .extension()
            .is_some_and(|ext| ext == "key" || ext == "pem")
}

fn is_denylisted_path(path: &str) -> bool {
    std::path::Path::new(path)
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(name) if name.to_str().is_none_or(is_denylisted_name)))
}

/// One structured seed entry: `{"source_path", "skipped"?, "turns"?: [{"assistant", "text"}]}`.
fn structured_item(entry: &str) -> Option<ScanItem> {
    let value: serde_json::Value = serde_json::from_str(entry.trim()).ok()?;
    let source_path = value.get("source_path")?.as_str()?.to_owned();
    let turns: Vec<SessionTurn> = value
        .get("turns")
        .and_then(serde_json::Value::as_array)
        .map(|turns| {
            turns
                .iter()
                .map(|t| SessionTurn {
                    assistant: t
                        .get("assistant")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    text: clip_turn(
                        t.get("text")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default(),
                    ),
                })
                .collect()
        })
        .unwrap_or_default();
    let skipped = value
        .get("skipped")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(turns.is_empty());
    Some(ScanItem {
        source_path,
        skipped,
        turns,
    })
}

/// The daemon's snapshot `Collector`: item and preview-byte caps in discovery order, one explicit summary per cap hit.
fn snapshot_items(path: &str, source: &ImportSource) -> Result<Vec<ScanItem>, Rejection> {
    let structured: Vec<Option<ScanItem>> = source
        .item_ids
        .iter()
        .map(|entry| structured_item(entry))
        .collect();
    let scanned = if !structured.is_empty() && structured.iter().all(Option::is_some) {
        structured.into_iter().flatten().collect()
    } else if structured.iter().any(Option::is_some) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    } else {
        vec![ScanItem {
            source_path: path.to_owned(),
            skipped: false,
            turns: parse_session(&source.item_ids)?,
        }]
    };
    let mut items = Vec::new();
    let (mut preview_bytes, mut bytes_closed, mut over_limit, mut over_bytes) =
        (0usize, false, 0usize, 0usize);
    let (mut total_turns, mut turns_closed, mut over_turns) = (0usize, false, 0usize);
    for mut item in scanned {
        if items.len() >= MAX_IMPORT_ITEMS {
            over_limit += 1;
            continue;
        }
        if bytes_closed {
            over_bytes += 1;
            continue;
        }
        if turns_closed {
            over_turns += 1;
            continue;
        }
        if item.source_path.len() > MAX_ITEM_SOURCE_PATH_BYTES {
            item = ScanItem {
                source_path: bounded(&item.source_path, "#skipped:path_too_long"),
                skipped: true,
                turns: Vec::new(),
            };
        }
        if !item.skipped {
            let bytes: usize = item.turns.iter().map(|t| t.text.len()).sum();
            if preview_bytes + bytes > MAX_PREVIEW_BYTES {
                bytes_closed = true;
                over_bytes += 1;
                continue;
            }
            if total_turns + item.turns.len() > MAX_SNAPSHOT_TURNS {
                turns_closed = true;
                over_turns += 1;
                continue;
            }
            preview_bytes += bytes;
            total_turns += item.turns.len();
        }
        items.push(item);
    }
    for (reason, excess) in [
        ("over_limit", over_limit),
        ("preview_bytes_limit", over_bytes),
        ("turn_limit", over_turns),
    ] {
        if excess > 0 {
            items.push(ScanItem {
                source_path: bounded(path, &format!("#skipped:{reason}:{excess}")),
                skipped: true,
                turns: Vec::new(),
            });
        }
    }
    if items.is_empty() {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(items)
}

fn snapshot_disposition(item: &ScanItem, copied: &BTreeSet<String>) -> v1::ImportItemDisposition {
    if item.skipped {
        v1::ImportItemDisposition::Skipped
    } else if copied.contains(&item.source_path) {
        v1::ImportItemDisposition::Duplicate
    } else {
        v1::ImportItemDisposition::New
    }
}

fn duplicate_items(items: &[v1::ImportItem]) -> u64 {
    items
        .iter()
        .filter(|item| item.disposition == Some(v1::ImportItemDisposition::Duplicate as i32))
        .count() as u64
}

/// The scan behind a fenced snapshot row must list exactly the previewed items, in order.
fn paired<'a>(row: &ImportRow, items: &'a [ScanItem]) -> Result<&'a [ScanItem], Rejection> {
    let same = row.items.len() == items.len()
        && row
            .items
            .iter()
            .zip(items)
            .all(|(item, scanned)| item.source_path == scanned.source_path);
    if !same {
        return Err(revision_conflict(row.revision().saturating_sub(1)));
    }
    Ok(items)
}

/// The daemon's `parse_session`: every non-blank line must be a JSON object, only user/assistant text is kept,
/// and a session with no text is refused.
fn parse_session(lines: &[String]) -> Result<Vec<SessionTurn>, Rejection> {
    let invalid = || issue(v1::IssueCode::InvalidArgument);
    let mut turns = Vec::new();
    for line in lines
        .iter()
        .flat_map(|chunk| chunk.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let value: serde_json::Value = serde_json::from_str(line).map_err(|_| invalid())?;
        if !value.is_object() {
            return Err(invalid());
        }
        let message = value.get("message").unwrap_or(&value);
        let assistant = match message
            .get("role")
            .or_else(|| value.get("type"))
            .and_then(serde_json::Value::as_str)
        {
            Some("user") => false,
            Some("assistant") => true,
            _ => continue,
        };
        let text = match message.get("content") {
            Some(serde_json::Value::String(text)) => text.clone(),
            Some(serde_json::Value::Array(blocks)) => blocks
                .iter()
                .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if text.trim().is_empty() {
            continue;
        }
        if turns.len() == MAX_SESSION_TURNS {
            return Err(issue(v1::IssueCode::SliceTooLarge));
        }
        turns.push(SessionTurn {
            assistant,
            text: clip_turn(&text),
        });
    }
    if turns.is_empty() {
        return Err(invalid());
    }
    Ok(turns)
}

/// The daemon's `contained_path` lexical rule: absolute, no `.`/`..` component.
fn contained_source_path(path: &str) -> bool {
    let given = std::path::Path::new(path);
    !path.is_empty()
        && given.is_absolute()
        && !given.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Pending,
    Approved,
    Revise,
    Waived,
}

impl Decision {
    fn proto(self) -> v1::DesignGateState {
        match self {
            Self::Pending => v1::DesignGateState::Pending,
            Self::Approved => v1::DesignGateState::Approved,
            Self::Revise => v1::DesignGateState::Revise,
            Self::Waived => v1::DesignGateState::Waived,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArtifactSource {
    /// A native design file plus the project root it was verified under.
    Native {
        path: String,
        project_id: String,
        root: String,
    },
    External(String),
}

#[derive(Debug, Clone)]
struct Artifact {
    source: ArtifactSource,
    digest: String,
}

/// One `design_approvals` row; decided rows are immutable, reverse states append.
#[derive(Debug, Clone)]
struct DesignRow {
    revision: u64,
    artifact: Option<Artifact>,
    decision: Decision,
    approver: Option<String>,
    decided_at: Option<DateTime<Utc>>,
    waiver_digest: Option<String>,
}

#[derive(Debug, Clone)]
struct Binding {
    revision: u64,
    content_digest: Option<String>,
    decision: Decision,
    node_revision: u64,
}

#[derive(Debug, Clone)]
struct Revocation {
    revision: u64,
    decided_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
struct NodeDesign {
    rows: Vec<DesignRow>,
    revocation: Option<Revocation>,
    binding: Option<Binding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Repo,
    Session,
    T3Code,
    ClaudeCode,
    Codex,
}

impl SourceKind {
    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "repo" => Some(Self::Repo),
            "session" => Some(Self::Session),
            "t3_code" | "umcode" | "t3" => Some(Self::T3Code),
            "claude_code" | "claude" => Some(Self::ClaudeCode),
            "codex" | "codex_cli" => Some(Self::Codex),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Session => "session",
            Self::T3Code => "t3_code",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    fn is_snapshot(self) -> bool {
        matches!(self, Self::T3Code | Self::ClaudeCode | Self::Codex)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportState {
    Previewed,
    Staged,
    Committed,
    Cancelled,
    Removed,
}

impl ImportState {
    fn can_move_to(self, to: Self) -> bool {
        matches!(
            (self, to),
            (Self::Previewed, Self::Staged | Self::Cancelled)
                | (Self::Staged, Self::Committed | Self::Cancelled)
                | (Self::Committed, Self::Removed)
        )
    }

    fn status(self) -> v1::ImportStatus {
        match self {
            Self::Previewed => v1::ImportStatus::Previewed,
            Self::Staged => v1::ImportStatus::Staged,
            Self::Committed => v1::ImportStatus::Committed,
            Self::Cancelled => v1::ImportStatus::Cancelled,
            Self::Removed => v1::ImportStatus::Removed,
        }
    }
}

#[derive(Debug, Clone)]
struct ImportRow {
    kind: SourceKind,
    path: String,
    state: ImportState,
    manifest: v1::ImportManifest,
    items: Vec<v1::ImportItem>,
    duplicate_policy: Option<v1::DuplicatePolicy>,
    fingerprint: String,
    created: Vec<v1::Ref>,
    mission_id: Option<String>,
}

impl ImportRow {
    fn revision(&self) -> u64 {
        ref_rev(&self.manifest.r#ref)
    }

    /// Revision-fenced state move; mirrors the daemon's `advance`.
    fn advance(&mut self, expected: u64, to: ImportState) -> Result<(), Rejection> {
        let current = self.revision();
        if expected != current || !self.state.can_move_to(to) {
            return Err(revision_conflict(current));
        }
        self.state = to;
        self.manifest.status = Some(to.status() as i32);
        if let Some(r) = self.manifest.r#ref.as_mut() {
            r.revision += 1;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct PlanWave4State {
    /// Keyed by `root/normalized_path`; a relative key is a legacy seed visible under every root.
    pub design_files: BTreeMap<String, DesignFile>,
    pub import_sources: BTreeMap<(String, String), ImportSource>,
    /// Project → bound repo root, as `project_repo_bindings`.
    pub project_roots: BTreeMap<String, String>,
    designs: BTreeMap<String, NodeDesign>,
    imports: BTreeMap<String, ImportRow>,
    /// Node → adoption recorded by `AdoptAgent`; live only while its agent owns the node and its baseline holds.
    adoptions: BTreeMap<String, AdoptionRecord>,
    /// Agent → owner-declared `SpawnRequest.owned_files`, as the daemon's `AgentMeta::owned_files`.
    agent_owned_files: BTreeMap<String, Vec<String>>,
}

/// The daemon's adoption record plus its `adopt.owner_epoch.*` stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdoptionRecord {
    agent_id: String,
    owner_stamp: String,
}

impl PlanWave4State {
    /// Voids a node's adoption baseline, as the daemon's `EditNode` owner reassignment does.
    pub(crate) fn clear_adoption(&mut self, node_id: &str) {
        self.adoptions.remove(node_id);
    }

    pub(crate) fn record_owned_files(&mut self, agent_id: &str, owned_files: &[String]) {
        if !owned_files.is_empty() {
            self.agent_owned_files
                .insert(agent_id.to_owned(), owned_files.to_vec());
        }
    }

    fn owned_files(&self, agent_id: &str) -> &[String] {
        self.agent_owned_files
            .get(agent_id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

fn normalize_design_path(path: &str) -> String {
    path.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn normalize_root(root: &str) -> String {
    format!("/{}", normalize_design_path(root))
}

impl PlanWave4State {
    /// The design file at `rel` under `root`; a root-less legacy seed matches any root.
    fn design_file(&self, root: &str, rel: &str) -> Option<&DesignFile> {
        let rel = normalize_design_path(rel);
        self.design_files
            .get(&normalize_root(&format!("{root}/{rel}")))
            .or_else(|| self.design_files.get(&rel))
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    akort_mesh::canon::sha256(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn reason_digest(reason: &str) -> String {
    format!("sha256:{}", sha256_hex(reason.as_bytes()))
}

fn glob_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| glob_match(rest, &path[skip..])),
        Some((segment, rest)) => path
            .split_first()
            .is_some_and(|(head, tail)| segment_match(segment, head) && glob_match(rest, tail)),
    }
}

fn segment_match(pattern: &str, segment: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            segment.len() >= prefix.len() + suffix.len()
                && segment.starts_with(prefix)
                && segment.ends_with(suffix)
        }
        None => pattern == segment,
    }
}

fn glob_matches_inside(pattern: &[&str], dir: &[&str]) -> bool {
    match pattern.split_first() {
        None => false,
        Some((&"**", rest)) => {
            rest.is_empty() || (0..=dir.len()).any(|skip| glob_matches_inside(rest, &dir[skip..]))
        }
        Some((segment, rest)) => match dir.split_first() {
            None => true,
            Some((head, tail)) => segment_match(segment, head) && glob_matches_inside(rest, tail),
        },
    }
}

/// The daemon's `is_ui_scope`: a UI-glob file, or a `/`-marked directory a UI glob can match inside.
fn is_ui_scope(scope: &str) -> bool {
    let globs = || UI_GLOBS.iter().map(|g| g.split('/').collect::<Vec<_>>());
    match scope.strip_suffix('/') {
        Some(dir) => {
            let segments: Vec<&str> = dir.split('/').collect();
            globs().any(|pattern| glob_matches_inside(&pattern, &segments))
        }
        None => {
            let segments: Vec<&str> = scope.split('/').collect();
            globs().any(|pattern| glob_match(&pattern, &segments))
        }
    }
}

/// The daemon's `canonical_scope`: a repo-relative file, or a directory keeping its `/` marker.
pub(crate) fn canonical_scope(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    let canonical = (!parts.is_empty()).then(|| parts.join("/"))?;
    Some(if path.ends_with('/') {
        canonical + "/"
    } else {
        canonical
    })
}

pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    let nested = |outer: &str, inner: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    a == b || nested(a, b) || nested(b, a)
}

fn binding_open_at(binding: &Binding, revision: u64) -> bool {
    binding.node_revision == revision
        && match binding.decision {
            Decision::Approved => binding.content_digest.is_some(),
            Decision::Waived => true,
            Decision::Pending | Decision::Revise => false,
        }
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

impl World {
    fn is_hotfix(&self, node_id: &str) -> bool {
        self.nodes
            .get(node_id)
            .is_some_and(|rec| rec.node.kind == Some(v1::PlanNodeKind::Hotfix as i32))
    }

    /// The daemon's `in_ui_scope`: the node's locks, its owner's declared files, and `extra` (the adopter's scope).
    fn node_in_ui_scope(&self, node_id: &str, extra: &[String]) -> bool {
        let declared = self
            .nodes
            .get(node_id)
            .map_or(&[][..], |rec| self.plan_w4.owned_files(&rec.node.owner));
        extra.iter().chain(declared).any(|path| is_ui_scope(path))
            || self
                .file_locks
                .values()
                .any(|lock| lock.holder_lane_id == node_id && is_ui_scope(&lock.canonical_path))
    }

    fn design_binding(&self, node_id: &str) -> Option<&Binding> {
        self.plan_w4.designs.get(node_id)?.binding.as_ref()
    }

    fn design_blocked(&self, node_id: &str) -> Rejection {
        let revision = self.nodes.get(node_id).map_or(0, |rec| rec.node.revision);
        Box::new(v1::Issue {
            code: Some(v1::IssueCode::GateBlocked as i32),
            blockers: Some(self.r("design_gate", node_id, revision)),
            blocker_count: Some(1),
            ..Default::default()
        })
    }

    /// True while a native artifact's file digest and project binding still match what was attached.
    fn native_ok(&self, mission_id: &str, artifact: &Artifact) -> bool {
        match &artifact.source {
            ArtifactSource::External(_) => true,
            ArtifactSource::Native {
                path,
                project_id,
                root,
            } => {
                let project = self
                    .missions
                    .get(mission_id)
                    .map(|m| m.mission.project_id.as_str());
                project == Some(project_id.as_str())
                    && self.plan_w4.project_roots.get(project_id) == Some(root)
                    && self
                        .plan_w4
                        .design_file(root, path)
                        .is_some_and(|file| file.content_digest == artifact.digest)
            }
        }
    }

    /// Re-confirms the binding against the latest row, revocations and the native file; fails closed.
    fn confirm_binding(&self, node_id: &str) -> Result<(), Rejection> {
        let Some(rec) = self.nodes.get(node_id) else {
            return Err(self.design_blocked(node_id));
        };
        let Some(design) = self.plan_w4.designs.get(node_id) else {
            return Ok(());
        };
        let Some(binding) = &design.binding else {
            return Ok(());
        };
        if design
            .revocation
            .as_ref()
            .is_some_and(|r| r.revision >= binding.revision)
        {
            return Err(self.design_blocked(node_id));
        }
        let Some(latest) = design.rows.last() else {
            return Err(self.design_blocked(node_id));
        };
        let digest = latest.artifact.as_ref().map(|a| a.digest.clone());
        let confirmed = latest.revision == binding.revision
            && latest.decision == binding.decision
            && digest == binding.content_digest;
        let native = latest
            .artifact
            .as_ref()
            .is_none_or(|a| self.native_ok(&rec.mission_id, a));
        if confirmed && native {
            Ok(())
        } else {
            Err(self.design_blocked(node_id))
        }
    }

    /// The daemon's `check_design_gate` with no extra paths: hotfixes and non-UI nodes pass; UI nodes need an open binding.
    pub(crate) fn check_design_gate(&self, node_id: &str) -> Result<(), Rejection> {
        self.check_design_gate_with(node_id, &[])
    }

    fn check_design_gate_with(&self, node_id: &str, extra: &[String]) -> Result<(), Rejection> {
        if self.is_hotfix(node_id) {
            return Ok(());
        }
        let structural = self
            .nodes
            .get(node_id)
            .map_or(0, |rec| rec.node.structural_revision);
        let open = self
            .design_binding(node_id)
            .is_some_and(|b| binding_open_at(b, structural))
            || !self.node_in_ui_scope(node_id, extra);
        if !open {
            return Err(self.design_blocked(node_id));
        }
        self.confirm_binding(node_id)
    }

    /// `GrantFiles` on a running lane: UI-expanding scopes need a binding at `resulting_revision`.
    pub(crate) fn check_design_gate_for_grant(
        &self,
        node_id: &str,
        new_scopes: &[String],
        resulting_revision: u64,
    ) -> Result<(), Rejection> {
        let running = self.nodes.get(node_id).is_some_and(|rec| rec.launched);
        if !running || self.is_hotfix(node_id) || !new_scopes.iter().any(|s| is_ui_scope(s)) {
            return Ok(());
        }
        let open = self
            .design_binding(node_id)
            .is_some_and(|b| binding_open_at(b, resulting_revision));
        if !open {
            return Err(self.design_blocked(node_id));
        }
        self.confirm_binding(node_id)
    }

    /// `(node_id, mission_id)` of a command's node target, as the daemon's `command_node_and_mission`.
    fn command_node(&self, ctx: &Ctx) -> Result<(String, String), Rejection> {
        let node_id =
            non_empty(&ctx.target.node_id).ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
        let rec = self
            .nodes
            .get(node_id)
            .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
        if non_empty(&ctx.target.mission_id).is_some_and(|m| m != rec.mission_id) {
            return Err(issue(v1::IssueCode::NotFound));
        }
        Ok((node_id.to_owned(), rec.mission_id.clone()))
    }

    fn next_design_revision(&self, node_id: &str) -> u64 {
        let design = self.plan_w4.designs.get(node_id);
        let rows = design
            .and_then(|d| d.rows.last())
            .map_or(0, |row| row.revision);
        let revoked = design
            .and_then(|d| d.revocation.as_ref())
            .map_or(0, |r| r.revision);
        rows.max(revoked) + 1
    }

    fn require_reviewed(&self, node_id: &str, reviewed: u64) -> Result<u64, Rejection> {
        let structural = self.nodes[node_id].node.structural_revision;
        if structural == reviewed {
            Ok(structural)
        } else {
            Err(revision_conflict(structural))
        }
    }

    /// The daemon's `decide_rev` for owner Approve / Revise decisions.
    fn decide_design(
        &mut self,
        node_id: &str,
        mission_id: &str,
        revision: u64,
        expected_digest: Option<&str>,
        reviewed: u64,
        decision: Decision,
    ) -> Result<u64, Rejection> {
        let binding = self
            .design_binding(node_id)
            .cloned()
            .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
        let structural = self.require_reviewed(node_id, reviewed)?;
        if decision == Decision::Approved && binding.node_revision != reviewed {
            return Err(revision_conflict(structural));
        }
        let digest_matches =
            expected_digest.is_none_or(|d| binding.content_digest.as_deref() == Some(d));
        if binding.revision != revision || !digest_matches {
            return Err(revision_conflict(binding.revision));
        }
        let now = self.now;
        let design = self
            .plan_w4
            .designs
            .get(node_id)
            .cloned()
            .unwrap_or_default();
        if binding.decision == Decision::Pending {
            let row = design
                .rows
                .iter()
                .find(|row| row.revision == revision && row.decision == Decision::Pending)
                .ok_or_else(|| revision_conflict(binding.revision))?;
            if decision == Decision::Approved
                && !row
                    .artifact
                    .as_ref()
                    .is_some_and(|a| self.native_ok(mission_id, a))
            {
                return Err(revision_conflict(binding.revision));
            }
            let design = self.plan_w4.designs.entry(node_id.to_owned()).or_default();
            if let Some(row) = design.rows.iter_mut().find(|r| r.revision == revision) {
                row.decision = decision;
                row.approver = Some(OWNER_PRINCIPAL.to_owned());
                row.decided_at = Some(now);
            }
            design.binding = Some(Binding {
                decision,
                ..binding
            });
            return Ok(revision);
        }
        let source = match (binding.decision, decision) {
            (Decision::Approved, Decision::Revise) | (Decision::Revise, Decision::Approved) => {
                design
                    .rows
                    .iter()
                    .find(|row| row.revision == revision && row.artifact.is_some())
            }
            (Decision::Waived, Decision::Revise) => {
                design.rows.iter().rev().find(|row| row.artifact.is_some())
            }
            _ => return Err(revision_conflict(binding.revision)),
        };
        let next = self.next_design_revision(node_id);
        let Some(artifact) = source.and_then(|row| row.artifact.clone()) else {
            if (binding.decision, decision) != (Decision::Waived, Decision::Revise) {
                return Err(revision_conflict(binding.revision));
            }
            let design = self.plan_w4.designs.entry(node_id.to_owned()).or_default();
            design.revocation = Some(Revocation {
                revision: next,
                decided_at: now,
            });
            design.binding = Some(Binding {
                revision: next,
                content_digest: None,
                decision: Decision::Revise,
                node_revision: structural,
            });
            return Ok(next);
        };
        if decision == Decision::Approved && !self.native_ok(mission_id, &artifact) {
            return Err(revision_conflict(binding.revision));
        }
        let digest = artifact.digest.clone();
        let design = self.plan_w4.designs.entry(node_id.to_owned()).or_default();
        design.rows.push(DesignRow {
            revision: next,
            artifact: Some(artifact),
            decision,
            approver: Some(OWNER_PRINCIPAL.to_owned()),
            decided_at: Some(now),
            waiver_digest: None,
        });
        design.binding = Some(Binding {
            revision: next,
            content_digest: Some(digest),
            decision,
            node_revision: structural,
        });
        Ok(next)
    }

    fn design_gate(&self, target: &v1::Target) -> R<v1::DesignGate> {
        if !target.environment_id.is_empty() && target.environment_id != self.env_id {
            return Err(ClientError::NotFound(
                "environment is not served by this host".into(),
            ));
        }
        let entity = non_empty(&target.entity_id);
        let node = non_empty(&target.node_id);
        let node_id = match (entity, node) {
            (Some(e), Some(n)) if e != n => {
                return Err(ClientError::InvalidArgument(
                    "target.node_id and target.entity_id disagree".into(),
                ));
            }
            (Some(e), _) => e,
            (None, _) => {
                return Err(ClientError::InvalidArgument(
                    "target.entity_id is required for DesignGate reads".into(),
                ));
            }
        };
        let not_found = || ClientError::InvalidPageCut("ISSUE_CODE_NOT_FOUND".into());
        let rec = self.nodes.get(node_id).ok_or_else(not_found)?;
        if non_empty(&target.mission_id).is_some_and(|m| m != rec.mission_id) {
            return Err(not_found());
        }
        let env = target.environment_id.as_str();
        let resolved = v1::Target {
            mission_id: Some(rec.mission_id.clone()),
            node_id: Some(node_id.to_owned()),
            entity_id: Some(node_id.to_owned()),
            ..target.clone()
        };
        let gate_artifact = |revision: u64| v1::DesignArtifact {
            r#ref: Some(super::world::rref(
                "design_gate",
                &format!("{node_id}@{revision}"),
                revision,
                env,
            )),
            plan_id: rec.mission_id.clone(),
            node_id: node_id.to_owned(),
            source: None,
            content_digest: String::new(),
            revision,
        };
        let pending = |artifact| v1::DesignGate {
            target: Some(resolved.clone()),
            state: Some(v1::DesignGateState::Pending as i32),
            artifact,
            decided_by: None,
            reason: None,
            decided_at: None,
        };
        let design = self.plan_w4.designs.get(node_id);
        let latest = design.and_then(|d| d.rows.last());
        let sql_rev = latest.map_or(0, |row| row.revision);
        if let Some(revocation) = design.and_then(|d| d.revocation.as_ref())
            && revocation.revision > sql_rev
        {
            return Ok(v1::DesignGate {
                target: Some(resolved),
                state: Some(v1::DesignGateState::Revise as i32),
                artifact: Some(gate_artifact(revocation.revision)),
                decided_by: Some(OWNER_PRINCIPAL.to_owned()),
                reason: None,
                decided_at: ts(revocation.decided_at),
            });
        }
        let Some(row) = latest else {
            return Ok(pending(None));
        };
        let artifact = Some(match &row.artifact {
            Some(artifact) => v1::DesignArtifact {
                r#ref: Some(super::world::rref(
                    "design_artifacts",
                    &format!("{node_id}@{}", row.revision),
                    row.revision,
                    env,
                )),
                plan_id: rec.mission_id.clone(),
                node_id: node_id.to_owned(),
                source: Some(match &artifact.source {
                    ArtifactSource::Native { path, .. } => {
                        v1::design_artifact::Source::Path(path.clone())
                    }
                    ArtifactSource::External(r) => {
                        v1::design_artifact::Source::ExternalRef(r.clone())
                    }
                }),
                content_digest: artifact.digest.clone(),
                revision: row.revision,
            },
            None => gate_artifact(row.revision),
        });
        let digest = row.artifact.as_ref().map(|a| a.digest.clone());
        let native = row
            .artifact
            .as_ref()
            .is_none_or(|a| self.native_ok(&rec.mission_id, a));
        let stale_open = matches!(row.decision, Decision::Approved | Decision::Waived)
            && (!native
                || !self.design_binding(node_id).is_some_and(|b| {
                    b.revision == row.revision
                        && b.decision == row.decision
                        && b.content_digest == digest
                        && b.node_revision == rec.node.structural_revision
                }));
        if stale_open {
            return Ok(pending(artifact));
        }
        Ok(v1::DesignGate {
            target: Some(resolved),
            state: Some(row.decision.proto() as i32),
            artifact,
            decided_by: row.approver.clone(),
            reason: row.waiver_digest.clone(),
            decided_at: row.decided_at.and_then(ts),
        })
    }

    /// The daemon's `adoptable_agent`: a running in-mission ad-hoc agent or depth-1 lead.
    fn adoptable_agent(
        &self,
        agent_id: &str,
        node_id: &str,
        mission_id: &str,
    ) -> Result<(), Rejection> {
        let rec = self
            .agents
            .get(agent_id)
            .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
        if rec.mission_id != mission_id {
            return Err(issue(v1::IssueCode::PermissionDenied));
        }
        let agent = &rec.agent;
        let depth_one = agent
            .parent_id
            .as_deref()
            .and_then(|parent| self.agents.get(parent))
            .is_some_and(|parent| parent.agent.parent_id.is_none());
        let owns_any_live_node = self
            .nodes
            .values()
            .any(|other| other.node.owner == agent_id && !other.done);
        let owns_other_running_node = self.nodes.iter().any(|(id, other)| {
            id != node_id && other.node.owner == agent_id && other.launched && !other.done
        });
        let in_wave = agent.wave_id.as_deref().is_some_and(|w| !w.is_empty());
        let ad_hoc = agent.parent_id.is_some() && !in_wave && !owns_any_live_node;
        let eligible = match agent.role_key.as_str() {
            "root" | "coordinator" | "sub_coordinator" | "watcher" | "reviewer"
            | "spec_reviewer" => false,
            "lead" => depth_one,
            _ => ad_hoc,
        };
        if !eligible {
            return Err(issue(v1::IssueCode::PermissionDenied));
        }
        if agent.state != Some(v1::AgentState::Running as i32) {
            return Err(issue(v1::IssueCode::GateBlocked));
        }
        if owns_other_running_node {
            return Err(revision_conflict(0));
        }
        Ok(())
    }

    /// The daemon's `mission_owner_stamp`: owner epoch plus owning environment.
    fn mission_owner_stamp(&self, mission_id: &str) -> String {
        self.missions.get(mission_id).map_or_else(
            || "0:".to_owned(),
            |m| format!("{}:{}", m.owner_epoch, m.execution_environment_id),
        )
    }

    /// The daemon's `has_live_adoption_with_stamp`: the adopter still owns the node under the current owner stamp.
    fn live_adoption(&self, node_id: &str, mission_id: &str) -> Option<&AdoptionRecord> {
        let owner = &self.nodes.get(node_id)?.node.owner;
        self.plan_w4.adoptions.get(node_id).filter(|record| {
            &record.agent_id == owner && record.owner_stamp == self.mission_owner_stamp(mission_id)
        })
    }

    /// The daemon's `adopter_scope`: the adopter's declared files as canonical scopes.
    fn adopter_scope(&self, agent_id: &str) -> Result<Vec<String>, Rejection> {
        let scope: BTreeSet<String> = self
            .plan_w4
            .owned_files(agent_id)
            .iter()
            .map(|path| canonical_scope(path).ok_or_else(|| issue(v1::IssueCode::InvalidArgument)))
            .collect::<Result<_, _>>()?;
        Ok(scope.into_iter().collect())
    }

    fn adopt(&mut self, ctx: &Ctx, agent_id: &str) -> Result<Committed, Rejection> {
        let (node_id, mission_id) = self.command_node(ctx)?;
        let rec = &self.nodes[&node_id];
        let node_rev = rec.node.revision;
        let adoption_ref = |w: &World, rev| w.r("plan_adoptions", &node_id, rev);
        if self.live_adoption(&node_id, &mission_id).is_some() {
            if rec.node.owner != agent_id {
                return Err(revision_conflict(node_rev));
            }
            return Ok(Committed::completed(adoption_ref(self, node_rev)));
        }
        if rec.done || rec.launched {
            return Err(Box::new(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                blockers: Some(self.r("plan_nodes", &node_id, node_rev)),
                blocker_count: Some(1),
                ..Default::default()
            }));
        }
        self.adoptable_agent(agent_id, &node_id, &mission_id)?;
        let rec = &self.nodes[&node_id];
        let owner_busy = !rec.node.owner.is_empty()
            && rec.node.owner != agent_id
            && self
                .agents
                .get(&rec.node.owner)
                .is_some_and(|a| a.agent.state == Some(v1::AgentState::Running as i32));
        if owner_busy {
            return Err(revision_conflict(node_rev));
        }
        let scope = self.adopter_scope(agent_id)?;
        let own: Vec<&v1::FileLock> = self
            .file_locks
            .values()
            .filter(|lock| lock.holder_lane_id == node_id)
            .collect();
        let node_repo = self.nodes[&node_id].repo_id.as_str();
        let conflicts: Vec<&v1::FileLock> = self
            .file_locks
            .values()
            .filter(|lock| lock.repo_id == node_repo && lock.holder_lane_id != node_id)
            .filter(|lock| {
                own.iter()
                    .map(|mine| mine.canonical_path.as_str())
                    .chain(scope.iter().map(String::as_str))
                    .any(|path| paths_overlap(path, &lock.canonical_path))
            })
            .collect();
        if let Some(first) = conflicts.first() {
            return Err(Box::new(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                winner: first.r#ref.clone(),
                blocker_count: Some(conflicts.len() as u64),
                ..Default::default()
            }));
        }
        self.check_design_gate_with(&node_id, &scope)?;
        let record = AdoptionRecord {
            agent_id: agent_id.to_owned(),
            owner_stamp: self.mission_owner_stamp(&mission_id),
        };
        if let Some(rec) = self.nodes.get_mut(&node_id) {
            rec.node.owner = agent_id.to_owned();
            rec.launched = true;
        }
        self.emit_node(&node_id);
        self.plan_w4.adoptions.insert(node_id.clone(), record);
        let rev = self.nodes[&node_id].node.revision;
        Ok(Committed::completed(adoption_ref(self, rev)))
    }

    fn load_import(&self, manifest: Option<&v1::Ref>) -> Result<ImportRow, Rejection> {
        let manifest = manifest
            .filter(|r| r.kind == MANIFESTS && !r.id.is_empty())
            .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
        self.plan_w4
            .imports
            .get(&manifest.id)
            .cloned()
            .ok_or_else(|| issue(v1::IssueCode::NotFound))
    }

    /// The admission rescan must still find the previewed source with its previewed fingerprint.
    fn fence_import(&self, row: &ImportRow) -> Result<ImportSource, Rejection> {
        let stale = || revision_conflict(row.revision().saturating_sub(1));
        let source = self
            .plan_w4
            .import_sources
            .get(&(row.kind.as_str().to_owned(), row.path.clone()))
            .ok_or_else(stale)?;
        if source.fingerprint != row.fingerprint {
            return Err(stale());
        }
        Ok(source.clone())
    }

    fn import_has_copy(&self, kind: SourceKind, path: &str) -> bool {
        match kind {
            SourceKind::Repo => self.plan_w4.project_roots.values().any(|root| root == path),
            SourceKind::Session => self.plan_w4.imports.values().any(|row| {
                row.state == ImportState::Committed
                    && row.kind == SourceKind::Session
                    && row.path == path
                    && row.items.iter().any(|item| item.copy_ref.is_some())
            }),
            SourceKind::T3Code | SourceKind::ClaudeCode | SourceKind::Codex => {
                self.copied_item_paths(kind).contains(path)
            }
        }
    }

    /// Item paths already copied by a committed import of this exact flavor; flavors never collide.
    fn copied_item_paths(&self, kind: SourceKind) -> BTreeSet<String> {
        self.plan_w4
            .imports
            .values()
            .filter(|row| row.state == ImportState::Committed && row.kind == kind)
            .flat_map(|row| row.items.iter())
            .filter(|item| item.copy_ref.is_some())
            .map(|item| item.source_path.clone())
            .collect()
    }

    fn save_import(&mut self, id: &str, row: ImportRow) -> Committed {
        let result = row.manifest.r#ref.clone().unwrap_or_default();
        self.plan_w4.imports.insert(id.to_owned(), row);
        Committed::completed(result)
    }

    fn create_import_project(&mut self, path: &str) -> (v1::Ref, Vec<v1::Ref>) {
        let id = self.next_id("project");
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .to_owned();
        let project_ref = self.r(PROJECTS, &id, 1);
        self.projects.insert(
            id.clone(),
            v1::Project {
                r#ref: Some(project_ref.clone()),
                name,
                workspace_ref: Some(self.r(REPO_BINDING_KIND, path, 0)),
                created_at: ts(self.now),
            },
        );
        self.plan_w4
            .project_roots
            .insert(id.clone(), path.to_owned());
        self.emit(Change::Invalidated(self.r(PROJECTS, &id, 0)));
        (project_ref.clone(), vec![project_ref])
    }

    /// The daemon's `create_transcript`: an inert thread whose turns carry scope metadata and speaker roles.
    fn create_import_transcript(
        &mut self,
        import_id: &str,
        mission_id: Option<&str>,
        source: &ImportSource,
    ) -> Result<(v1::Ref, Vec<v1::Ref>), Rejection> {
        let turns = parse_session(&source.item_ids)?;
        Ok(self.create_import_transcript_turns(import_id, mission_id, turns))
    }

    fn create_import_transcript_turns(
        &mut self,
        import_id: &str,
        mission_id: Option<&str>,
        turns: Vec<SessionTurn>,
    ) -> (v1::Ref, Vec<v1::Ref>) {
        let thread_id = format!("{IMPORT_THREAD_PREFIX}{import_id}");
        let turn_id = format!("turn-{thread_id}");
        let quoted = |value: &str| serde_json::Value::from(value).to_string();
        let mission =
            mission_id.map_or_else(String::new, |m| format!(",\"mission_id\":{}", quoted(m)));
        let author_id = format!(
            "{IMPORT_AUTHOR_PREFIX}{{\"import_id\":{},\"creator\":{}{mission},\"scrubbed\":{}}}",
            quoted(import_id),
            quoted(OWNER_PRINCIPAL),
            !turns.is_empty(),
        );
        let mut created = Vec::with_capacity(turns.len());
        for (index, turn) in turns.into_iter().enumerate() {
            let (role, label) = if turn.assistant {
                (
                    v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
                    "Imported assistant",
                )
            } else {
                (
                    v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                    "Imported user",
                )
            };
            let id = self.next_id(TRANSCRIPT);
            let item_ref = self.r(TRANSCRIPT, &id, 1);
            let item = v1::TranscriptItem {
                r#ref: Some(item_ref.clone()),
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                ordinal: index as u64 + 1,
                occurred_at: ts(self.now),
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: author_id.clone(),
                    text: turn.text,
                    continuation_ref: None,
                    author_role: Some(role as i32),
                    author_label: Some(label.to_owned()),
                })),
                ..Default::default()
            };
            self.transcript.insert(id, item.clone());
            self.emit(Change::TranscriptItem(item));
            created.push(item_ref);
        }
        (self.r(THREADS, &thread_id, 0), created)
    }

    fn remove_import_copy(&mut self, row: &ImportRow, copy: &v1::Ref) -> Result<(), Rejection> {
        let gate = |count: u64| -> Rejection {
            Box::new(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                blockers: Some(copy.clone()),
                blocker_count: Some(count),
                ..Default::default()
            })
        };
        match row.kind {
            SourceKind::Repo => {
                let missions = self
                    .missions
                    .values()
                    .filter(|m| m.mission.project_id == copy.id)
                    .count() as u64;
                if missions > 0 {
                    return Err(gate(missions));
                }
                if self.plan_w4.project_roots.get(&copy.id) != Some(&row.path) {
                    return Err(gate(1));
                }
                self.plan_w4.project_roots.remove(&copy.id);
                self.projects.remove(&copy.id);
                self.emit(Change::Deleted(self.r(PROJECTS, &copy.id, 0)));
            }
            SourceKind::Session
            | SourceKind::T3Code
            | SourceKind::ClaudeCode
            | SourceKind::Codex => {
                let present = self
                    .transcript
                    .values()
                    .filter(|item| item.thread_id == copy.id)
                    .count();
                if present != row.created.len() {
                    return Err(gate(1));
                }
                for created in &row.created {
                    self.transcript.remove(&created.id);
                    self.emit(Change::Deleted(self.r(TRANSCRIPT, &created.id, 0)));
                }
            }
        }
        Ok(())
    }
}

fn requested_mission(ctx: &Ctx) -> Option<String> {
    non_empty(&ctx.target.mission_id).map(str::to_owned)
}

impl Shared {
    pub(crate) fn adopt_agent(&self, req: v1::AdoptAgentRequest) -> R<v1::Receipt> {
        self.command("adopt_agent", &req, req.meta.as_ref(), |w, ctx| {
            w.adopt(ctx, &req.agent_id)
        })
    }

    pub(crate) fn attach_design(&self, req: v1::AttachDesignRequest) -> R<v1::Receipt> {
        akort_proto::validate_attach_design(&req)?;
        self.command("attach_design", &req, req.meta.as_ref(), |w, ctx| {
            use v1::attach_design_request::Source;
            let (node_id, mission_id) = w.command_node(ctx)?;
            let source = match req.source.as_ref() {
                Some(Source::ExternalRef(r)) => ArtifactSource::External(r.clone()),
                Some(Source::Path(path)) => {
                    let project_id = w
                        .missions
                        .get(&mission_id)
                        .map(|m| m.mission.project_id.clone())
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| issue(v1::IssueCode::Unsupported))?;
                    let root = w
                        .plan_w4
                        .project_roots
                        .get(&project_id)
                        .cloned()
                        .ok_or_else(|| issue(v1::IssueCode::Unsupported))?;
                    let file = w
                        .plan_w4
                        .design_file(&root, path)
                        .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                    if !file.valid_json {
                        return Err(issue(v1::IssueCode::InvalidArgument));
                    }
                    if file.content_digest != req.content_digest {
                        return Err(revision_conflict(0));
                    }
                    ArtifactSource::Native {
                        path: path.clone(),
                        project_id,
                        root,
                    }
                }
                None => return Err(issue(v1::IssueCode::InvalidArgument)),
            };
            let rev = w.next_design_revision(&node_id);
            let structural = w.nodes[&node_id].node.structural_revision;
            let design = w.plan_w4.designs.entry(node_id.clone()).or_default();
            design.rows.push(DesignRow {
                revision: rev,
                artifact: Some(Artifact {
                    source,
                    digest: req.content_digest.clone(),
                }),
                decision: Decision::Pending,
                approver: None,
                decided_at: None,
                waiver_digest: None,
            });
            design.binding = Some(Binding {
                revision: rev,
                content_digest: Some(req.content_digest.clone()),
                decision: Decision::Pending,
                node_revision: structural,
            });
            Ok(Committed::completed(w.r(
                "design_artifacts",
                &format!("{node_id}@{rev}"),
                rev,
            )))
        })
    }

    pub(crate) fn get_design_gate(&self, target: v1::Target) -> R<v1::DesignGate> {
        self.world.lock().design_gate(&target)
    }

    pub(crate) fn approve_design(&self, req: v1::ApproveDesignRequest) -> R<v1::Receipt> {
        akort_proto::validate_approve_design(&req)?;
        self.command("approve_design", &req, req.meta.as_ref(), |w, ctx| {
            let (node_id, mission_id) = w.command_node(ctx)?;
            let rev = w.decide_design(
                &node_id,
                &mission_id,
                req.artifact_revision,
                Some(&req.content_digest),
                ctx.expected_revision,
                Decision::Approved,
            )?;
            Ok(Committed::completed(w.r("design_gate", &node_id, rev)))
        })
    }

    pub(crate) fn revise_design(&self, req: v1::ReviseDesignRequest) -> R<v1::Receipt> {
        akort_proto::validate_revise_design(&req)?;
        self.command("revise_design", &req, req.meta.as_ref(), |w, ctx| {
            let (node_id, mission_id) = w.command_node(ctx)?;
            let rev = w.decide_design(
                &node_id,
                &mission_id,
                req.artifact_revision,
                None,
                ctx.expected_revision,
                Decision::Revise,
            )?;
            Ok(Committed::completed(w.r("design_gate", &node_id, rev)))
        })
    }

    pub(crate) fn waive_design_gate(&self, req: v1::WaiveDesignGateRequest) -> R<v1::Receipt> {
        akort_proto::validate_waive_design_gate(&req)?;
        self.command("waive_design_gate", &req, req.meta.as_ref(), |w, ctx| {
            let (node_id, _) = w.command_node(ctx)?;
            let reason = req.reason.trim();
            if reason.is_empty() || reason.len() > MAX_WAIVER_REASON_BYTES {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let structural = w.require_reviewed(&node_id, ctx.expected_revision)?;
            let rev = w.next_design_revision(&node_id);
            let now = w.now;
            let design = w.plan_w4.designs.entry(node_id.clone()).or_default();
            design.rows.push(DesignRow {
                revision: rev,
                artifact: None,
                decision: Decision::Waived,
                approver: Some(OWNER_PRINCIPAL.to_owned()),
                decided_at: Some(now),
                waiver_digest: Some(reason_digest(reason)),
            });
            design.binding = Some(Binding {
                revision: rev,
                content_digest: None,
                decision: Decision::Waived,
                node_revision: structural,
            });
            Ok(Committed::completed(w.r("design_gate", &node_id, rev)))
        })
    }

    pub(crate) fn preview_import(&self, req: v1::PreviewImportRequest) -> R<v1::Receipt> {
        self.command("preview_import", &req, req.meta.as_ref(), |w, ctx| {
            let source_ref = req.source_ref.as_ref();
            let kind = source_ref
                .and_then(|s| SourceKind::parse(&s.kind))
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let path = source_ref.map(|s| s.id.clone()).unwrap_or_default();
            if !contained_source_path(&path) || (kind.is_snapshot() && is_denylisted_path(&path)) {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let source = w
                .plan_w4
                .import_sources
                .get(&(kind.as_str().to_owned(), path.clone()))
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            if kind == SourceKind::Session {
                parse_session(&source.item_ids)?;
            }
            let scanned = if kind.is_snapshot() {
                Some(snapshot_items(&path, &source)?)
            } else {
                None
            };
            let mission_id = requested_mission(ctx);
            if mission_id
                .as_ref()
                .is_some_and(|m| !w.missions.contains_key(m))
            {
                return Err(issue(v1::IssueCode::NotFound));
            }
            let id = w.next_id("import");
            if let Some(scanned) = scanned {
                let copied = w.copied_item_paths(kind);
                let items: Vec<v1::ImportItem> = scanned
                    .iter()
                    .enumerate()
                    .map(|(index, item)| v1::ImportItem {
                        r#ref: Some(w.r(ITEMS, &format!("{id}:{index:06}"), 1)),
                        manifest_id: id.clone(),
                        source_path: item.source_path.clone(),
                        disposition: Some(snapshot_disposition(item, &copied) as i32),
                        copy_ref: None,
                    })
                    .collect();
                let row = ImportRow {
                    kind,
                    path: path.clone(),
                    state: ImportState::Previewed,
                    manifest: v1::ImportManifest {
                        r#ref: Some(w.r(MANIFESTS, &id, 1)),
                        source_ref: Some(w.r(kind.as_str(), &path, 0)),
                        status: Some(ImportState::Previewed.status() as i32),
                        item_count: items.len() as u64,
                        duplicate_count: duplicate_items(&items),
                        created_at: ts(w.now),
                    },
                    items,
                    duplicate_policy: None,
                    fingerprint: source.fingerprint,
                    created: Vec::new(),
                    mission_id,
                };
                return Ok(w.save_import(&id, row));
            }
            let duplicate = w.import_has_copy(kind, &path);
            let disposition = if duplicate {
                v1::ImportItemDisposition::Duplicate
            } else {
                v1::ImportItemDisposition::New
            };
            let row = ImportRow {
                kind,
                path: path.clone(),
                state: ImportState::Previewed,
                manifest: v1::ImportManifest {
                    r#ref: Some(w.r(MANIFESTS, &id, 1)),
                    source_ref: Some(w.r(kind.as_str(), &path, 0)),
                    status: Some(ImportState::Previewed.status() as i32),
                    item_count: 1,
                    duplicate_count: u64::from(duplicate),
                    created_at: ts(w.now),
                },
                items: vec![v1::ImportItem {
                    r#ref: Some(w.r(ITEMS, &id, 1)),
                    manifest_id: id.clone(),
                    source_path: path,
                    disposition: Some(disposition as i32),
                    copy_ref: None,
                }],
                duplicate_policy: None,
                fingerprint: source.fingerprint,
                created: Vec::new(),
                mission_id,
            };
            Ok(w.save_import(&id, row))
        })
    }

    pub(crate) fn stage_import(&self, req: v1::StageImportRequest) -> R<v1::Receipt> {
        self.command("stage_import", &req, req.meta.as_ref(), |w, ctx| {
            let policy = match req.duplicate_policy {
                None => v1::DuplicatePolicy::Skip,
                Some(raw) => v1::DuplicatePolicy::try_from(raw)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?,
            };
            if policy == v1::DuplicatePolicy::Replace {
                return Err(issue(v1::IssueCode::Unsupported));
            }
            let mut row = w.load_import(req.manifest_ref.as_ref())?;
            row.advance(ctx.expected_revision, ImportState::Staged)?;
            let source = w.fence_import(&row)?;
            row.duplicate_policy = Some(policy);
            if row.kind.is_snapshot() {
                let copied = w.copied_item_paths(row.kind);
                let scanned = snapshot_items(&row.path, &source)?;
                let scanned = paired(&row, &scanned)?;
                for (item, scanned) in row.items.iter_mut().zip(scanned) {
                    item.disposition = Some(snapshot_disposition(scanned, &copied) as i32);
                }
                row.manifest.duplicate_count = duplicate_items(&row.items);
                let id = ref_id(&row.manifest.r#ref).to_owned();
                return Ok(w.save_import(&id, row));
            }
            let duplicate = w.import_has_copy(row.kind, &row.path);
            let disposition = if duplicate {
                v1::ImportItemDisposition::Duplicate
            } else {
                v1::ImportItemDisposition::New
            };
            for item in &mut row.items {
                item.disposition = Some(disposition as i32);
            }
            row.manifest.duplicate_count = u64::from(duplicate);
            let id = ref_id(&row.manifest.r#ref).to_owned();
            Ok(w.save_import(&id, row))
        })
    }

    pub(crate) fn commit_import(&self, req: v1::CommitImportRequest) -> R<v1::Receipt> {
        self.command("commit_import", &req, req.meta.as_ref(), |w, ctx| {
            let mut row = w.load_import(req.manifest_ref.as_ref())?;
            row.advance(ctx.expected_revision, ImportState::Committed)?;
            let source = w.fence_import(&row)?;
            if let Some(commit_mission) = requested_mission(ctx) {
                match row.mission_id.as_deref() {
                    Some(preview) if preview != commit_mission => {
                        return Err(issue(v1::IssueCode::InvalidArgument));
                    }
                    Some(_) => {}
                    None => row.mission_id = Some(commit_mission),
                }
            }
            if row
                .mission_id
                .as_ref()
                .is_some_and(|m| !w.missions.contains_key(m))
            {
                return Err(issue(v1::IssueCode::NotFound));
            }
            let id = ref_id(&row.manifest.r#ref).to_owned();
            let keep_both = row.duplicate_policy == Some(v1::DuplicatePolicy::KeepBoth);
            if row.kind.is_snapshot() {
                let copied = w.copied_item_paths(row.kind);
                let scanned = snapshot_items(&row.path, &source)?;
                let scanned = paired(&row, &scanned)?;
                let mut imported = Vec::new();
                let mut turns = Vec::new();
                for (index, (item, scanned)) in row.items.iter_mut().zip(scanned).enumerate() {
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                    item.copy_ref = None;
                    if !scanned.skipped && (keep_both || !copied.contains(&item.source_path)) {
                        imported.push(index);
                        turns.extend(scanned.turns.iter().cloned());
                    }
                }
                if turns.is_empty() {
                    row.created = Vec::new();
                    return Ok(w.save_import(&id, row));
                }
                let mission_id = row.mission_id.clone();
                let (copy, created) =
                    w.create_import_transcript_turns(&id, mission_id.as_deref(), turns);
                row.created = created;
                for index in imported {
                    let item = &mut row.items[index];
                    item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
                    item.copy_ref = Some(copy.clone());
                }
                let committed = w.save_import(&id, row);
                return Ok(Committed {
                    phase: v1::ReceiptPhase::Completed,
                    revision: committed.revision,
                    result: Some(copy),
                });
            }
            if w.import_has_copy(row.kind, &row.path) && !keep_both {
                for item in &mut row.items {
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                }
                return Ok(w.save_import(&id, row));
            }
            let (copy, created) = match row.kind {
                SourceKind::Repo => w.create_import_project(&row.path),
                SourceKind::Session => {
                    let mission_id = row.mission_id.clone();
                    w.create_import_transcript(&id, mission_id.as_deref(), &source)?
                }
                SourceKind::T3Code | SourceKind::ClaudeCode | SourceKind::Codex => {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
            };
            row.created = created;
            for item in &mut row.items {
                item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
                item.copy_ref = Some(copy.clone());
            }
            let committed = w.save_import(&id, row);
            Ok(Committed {
                phase: v1::ReceiptPhase::Completed,
                revision: committed.revision,
                result: Some(copy),
            })
        })
    }

    pub(crate) fn cancel_import(&self, req: v1::CancelImportRequest) -> R<v1::Receipt> {
        self.command("cancel_import", &req, req.meta.as_ref(), |w, ctx| {
            let mut row = w.load_import(req.manifest_ref.as_ref())?;
            row.advance(ctx.expected_revision, ImportState::Cancelled)?;
            let id = ref_id(&row.manifest.r#ref).to_owned();
            Ok(w.save_import(&id, row))
        })
    }

    pub(crate) fn remove_import(&self, req: v1::RemoveImportRequest) -> R<v1::Receipt> {
        self.command("remove_import", &req, req.meta.as_ref(), |w, ctx| {
            let copy = req
                .copy_ref
                .as_ref()
                .filter(|c| matches!(c.kind.as_str(), PROJECTS | THREADS) && !c.id.is_empty())
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let mut row = w
                .plan_w4
                .imports
                .values()
                .find(|row| {
                    row.state == ImportState::Committed
                        && row.items.iter().any(|item| {
                            item.copy_ref
                                .as_ref()
                                .is_some_and(|c| c.kind == copy.kind && c.id == copy.id)
                        })
                })
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            row.advance(ctx.expected_revision, ImportState::Removed)?;
            for created in &row.created {
                let current = match created.kind.as_str() {
                    PROJECTS => w.projects.get(&created.id).map(|p| ref_rev(&p.r#ref)),
                    TRANSCRIPT => w.transcript.get(&created.id).map(|t| ref_rev(&t.r#ref)),
                    _ => None,
                };
                if current != Some(created.revision) {
                    return Err(Box::new(v1::Issue {
                        code: Some(v1::IssueCode::GateBlocked as i32),
                        blockers: Some(created.clone()),
                        blocker_count: Some(1),
                        ..Default::default()
                    }));
                }
            }
            w.remove_import_copy(&row, copy)?;
            let id = ref_id(&row.manifest.r#ref).to_owned();
            Ok(w.save_import(&id, row))
        })
    }
}

impl World {
    pub(crate) fn import_manifest_rows(&self) -> Vec<Row<v1::ImportManifest>> {
        self.plan_w4
            .imports
            .iter()
            .map(|(id, row)| Row::new(id.clone(), id.clone(), row.manifest.clone()))
            .collect()
    }

    pub(crate) fn import_item_rows(&self, manifest_id: &str) -> Vec<Row<v1::ImportItem>> {
        self.plan_w4
            .imports
            .get(manifest_id)
            .map(|row| {
                row.items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let key = format!("{manifest_id}:{index:06}");
                        Row::new(key.clone(), key, item.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub(crate) fn inject_seed_design_file(
    w: &mut World,
    path: String,
    content_digest: String,
    valid_json: bool,
) -> Result<(), ClientError> {
    let key = if path.starts_with('/') {
        normalize_root(&path)
    } else {
        normalize_design_path(&path)
    };
    w.plan_w4.design_files.insert(
        key,
        DesignFile {
            content_digest,
            valid_json,
        },
    );
    Ok(())
}

pub(crate) fn inject_seed_import_source(
    w: &mut World,
    kind: String,
    path: String,
    fingerprint: String,
    _title: String,
    item_ids: Vec<String>,
) -> Result<(), ClientError> {
    let kind = SourceKind::parse(&kind)
        .ok_or_else(|| ClientError::InvalidArgument(format!("import source kind {kind}")))?
        .as_str()
        .to_owned();
    w.plan_w4.import_sources.insert(
        (kind, path),
        ImportSource {
            fingerprint,
            item_ids,
        },
    );
    Ok(())
}

pub(crate) fn inject_set_project_root(
    w: &mut World,
    project_id: String,
    root_path: String,
) -> Result<(), ClientError> {
    if !w.projects.contains_key(&project_id) {
        return Err(ClientError::NotFound(format!("project {project_id}")));
    }
    w.plan_w4.project_roots.insert(project_id, root_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow::ShadowBackend;
    use crate::shadow::atlas::{MISSION_LIVE, NODE_MAP_VIEW};

    fn meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(target),
            expected_revision,
            device_id: crate::grpc::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
        })
    }

    fn node_target() -> v1::Target {
        v1::Target {
            mission_id: Some(MISSION_LIVE.to_owned()),
            node_id: Some(NODE_MAP_VIEW.to_owned()),
            ..Default::default()
        }
    }

    fn outcome(receipt: &v1::Receipt) -> (Option<i32>, Option<i32>, u64) {
        (
            receipt.phase,
            receipt.issue.as_ref().and_then(|i| i.code),
            receipt.revision,
        )
    }

    const COMPLETED: Option<i32> = Some(v1::ReceiptPhase::Completed as i32);
    const REJECTED: Option<i32> = Some(v1::ReceiptPhase::Rejected as i32);

    #[test]
    fn design_gate_attach_approve_goes_stale_on_structural_edit_and_waives_by_digest() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        let digest = "a".repeat(64);
        let path = "web/map.akort.design.json".to_owned();
        let structural = {
            let mut w = shared.world.lock();
            let project = w.missions[MISSION_LIVE].mission.project_id.clone();
            inject_set_project_root(&mut w, project, "/repo".into()).unwrap();
            inject_seed_design_file(&mut w, path.clone(), digest.clone(), true).unwrap();
            let lock = w.file_locks.values().next().cloned().unwrap();
            w.file_locks.insert(
                "lock-ui".into(),
                v1::FileLock {
                    canonical_path: "web/components/Map.tsx".into(),
                    holder_lane_id: NODE_MAP_VIEW.into(),
                    ..lock
                },
            );
            assert!(w.check_design_gate(NODE_MAP_VIEW).is_err());
            w.nodes[NODE_MAP_VIEW].node.structural_revision
        };

        let attach = |digest: &str| {
            shared
                .attach_design(v1::AttachDesignRequest {
                    meta: meta(node_target(), 0),
                    source: Some(v1::attach_design_request::Source::Path(path.clone())),
                    content_digest: digest.to_owned(),
                })
                .unwrap()
        };
        assert_eq!(
            outcome(&attach(&"b".repeat(64))),
            (REJECTED, Some(v1::IssueCode::RevisionConflict as i32), 0)
        );
        let attached = attach(&digest);
        assert_eq!(outcome(&attached), (COMPLETED, None, 1));
        assert_eq!(
            attached
                .result
                .as_ref()
                .map(|r| (r.kind.as_str(), r.id.as_str())),
            Some(("design_artifacts", "node-map-view@1"))
        );

        let approve = |expected| {
            shared
                .approve_design(v1::ApproveDesignRequest {
                    meta: meta(node_target(), expected),
                    artifact_revision: 1,
                    content_digest: digest.clone(),
                })
                .unwrap()
        };
        assert_eq!(
            outcome(&approve(structural + 1)),
            (
                REJECTED,
                Some(v1::IssueCode::RevisionConflict as i32),
                structural
            )
        );
        assert_eq!(outcome(&approve(structural)), (COMPLETED, None, 1));
        assert!(shared.world.lock().check_design_gate(NODE_MAP_VIEW).is_ok());
        let gate_target = v1::Target {
            entity_id: Some(NODE_MAP_VIEW.to_owned()),
            ..Default::default()
        };
        let gate = shared.get_design_gate(gate_target.clone()).unwrap();
        assert_eq!(gate.state, Some(v1::DesignGateState::Approved as i32));

        shared
            .world
            .lock()
            .nodes
            .get_mut(NODE_MAP_VIEW)
            .unwrap()
            .node
            .structural_revision += 1;
        assert!(
            shared
                .world
                .lock()
                .check_design_gate(NODE_MAP_VIEW)
                .is_err()
        );
        let gate = shared.get_design_gate(gate_target).unwrap();
        assert_eq!(gate.state, Some(v1::DesignGateState::Pending as i32));

        let waived = shared
            .waive_design_gate(v1::WaiveDesignGateRequest {
                meta: meta(node_target(), structural + 1),
                reason: "  ship it  ".into(),
            })
            .unwrap();
        assert_eq!(outcome(&waived), (COMPLETED, None, 2));
        let gate = shared
            .get_design_gate(v1::Target {
                entity_id: Some(NODE_MAP_VIEW.to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            (gate.state, gate.reason),
            (
                Some(v1::DesignGateState::Waived as i32),
                Some(format!("sha256:{}", sha256_hex(b"ship it")))
            )
        );
        assert_eq!(
            shared.get_design_gate(v1::Target {
                entity_id: Some("node-missing".into()),
                ..Default::default()
            }),
            Err(ClientError::InvalidPageCut("ISSUE_CODE_NOT_FOUND".into()))
        );
    }

    #[test]
    fn design_files_stay_isolated_per_project_root_and_reads_fence_the_environment() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        let digest = "c".repeat(64);
        let path = "design/map.akort.design.json".to_owned();
        {
            let mut w = shared.world.lock();
            let project = w.missions[MISSION_LIVE].mission.project_id.clone();
            inject_set_project_root(&mut w, project, "/repo-b".into()).unwrap();
            inject_seed_design_file(&mut w, format!("/repo-a/{path}"), digest.clone(), true)
                .unwrap();
            assert!(w.plan_w4.design_file("/repo-a", &path).is_some());
            assert!(
                w.plan_w4
                    .design_file("/repo-a/", &format!("./{path}"))
                    .is_some()
            );
            assert!(w.plan_w4.design_file("/repo-b", &path).is_none());
        }
        let attach = shared
            .attach_design(v1::AttachDesignRequest {
                meta: meta(node_target(), 0),
                source: Some(v1::attach_design_request::Source::Path(path.clone())),
                content_digest: digest.clone(),
            })
            .unwrap();
        assert_eq!(
            outcome(&attach),
            (REJECTED, Some(v1::IssueCode::NotFound as i32), 0),
            "another project's design file is invisible"
        );
        inject_seed_design_file(
            &mut shared.world.lock(),
            format!("/repo-b/{path}"),
            digest.clone(),
            true,
        )
        .unwrap();
        let attach = shared
            .attach_design(v1::AttachDesignRequest {
                meta: meta(node_target(), 0),
                source: Some(v1::attach_design_request::Source::Path(path)),
                content_digest: digest,
            })
            .unwrap();
        assert_eq!(outcome(&attach), (COMPLETED, None, 1));
        assert!(matches!(
            shared.get_design_gate(v1::Target {
                environment_id: "env-nowhere".into(),
                entity_id: Some(NODE_MAP_VIEW.to_owned()),
                ..Default::default()
            }),
            Err(ClientError::NotFound(_))
        ));
    }

    #[test]
    fn repo_import_previews_stages_commits_and_removes_its_project() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        inject_seed_import_source(
            &mut shared.world.lock(),
            "repo".into(),
            "/src/atlas-copy".into(),
            "fp-1".into(),
            "Atlas copy".into(),
            Vec::new(),
        )
        .unwrap();
        let none = v1::Target::default();
        let preview = shared
            .preview_import(v1::PreviewImportRequest {
                meta: meta(none.clone(), 0),
                source_ref: Some(v1::Ref {
                    kind: "repo".into(),
                    id: "/src/atlas-copy".into(),
                    ..Default::default()
                }),
            })
            .unwrap();
        assert_eq!(outcome(&preview), (COMPLETED, None, 1));
        let manifest = preview.result.clone();
        let staged = shared
            .stage_import(v1::StageImportRequest {
                meta: meta(none.clone(), 1),
                manifest_ref: manifest.clone(),
                duplicate_policy: None,
            })
            .unwrap();
        assert_eq!(outcome(&staged), (COMPLETED, None, 2));
        let cancel_late = shared
            .cancel_import(v1::CancelImportRequest {
                meta: meta(none.clone(), 1),
                manifest_ref: manifest.clone(),
            })
            .unwrap();
        assert_eq!(
            outcome(&cancel_late),
            (REJECTED, Some(v1::IssueCode::RevisionConflict as i32), 2)
        );
        let committed = shared
            .commit_import(v1::CommitImportRequest {
                meta: meta(none.clone(), 2),
                manifest_ref: manifest,
            })
            .unwrap();
        assert_eq!(committed.phase, COMPLETED);
        let copy = committed.result.clone().unwrap();
        assert_eq!(copy.kind, PROJECTS);
        assert!(shared.world.lock().projects.contains_key(&copy.id));

        let removed = shared
            .remove_import(v1::RemoveImportRequest {
                meta: meta(none, 3),
                copy_ref: Some(copy.clone()),
            })
            .unwrap();
        assert_eq!(outcome(&removed), (COMPLETED, None, 4));
        assert!(!shared.world.lock().projects.contains_key(&copy.id));
    }

    fn snapshot_entry(path: &str, text: &str) -> String {
        serde_json::json!({
            "source_path": path,
            "turns": [{"assistant": false, "text": text}],
        })
        .to_string()
    }

    fn preview_kind(shared: &Shared, kind: &str, path: &str) -> v1::Receipt {
        shared
            .preview_import(v1::PreviewImportRequest {
                meta: meta(v1::Target::default(), 0),
                source_ref: Some(v1::Ref {
                    kind: kind.into(),
                    id: path.into(),
                    ..Default::default()
                }),
            })
            .unwrap()
    }

    fn import_items(shared: &Shared, manifest: &v1::Receipt) -> Vec<v1::ImportItem> {
        let id = ref_id(&manifest.result);
        shared
            .world
            .lock()
            .import_item_rows(id)
            .into_iter()
            .map(|row| row.item)
            .collect()
    }

    #[test]
    fn snapshot_previews_cap_items_and_isolate_duplicates_per_flavor() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        let many: Vec<String> = (0..505)
            .map(|i| snapshot_entry(&format!("/snap/many#t{i}"), "hello"))
            .collect();
        let seed = |kind: &str, path: &str, entries: Vec<String>| {
            inject_seed_import_source(
                &mut shared.world.lock(),
                kind.into(),
                path.into(),
                "fp".into(),
                String::new(),
                entries,
            )
            .unwrap();
        };
        seed("umcode", "/snap/many", many);
        let preview = preview_kind(shared, "t3", "/snap/many");
        let items = import_items(shared, &preview);
        assert_eq!(items.len(), MAX_IMPORT_ITEMS + 1);
        let summary = items.last().unwrap();
        assert_eq!(summary.source_path, "/snap/many#skipped:over_limit:5");
        assert_eq!(
            summary.disposition,
            Some(v1::ImportItemDisposition::Skipped as i32)
        );
        let manifest = shared
            .world
            .lock()
            .plan_w4
            .imports
            .values()
            .next()
            .unwrap()
            .manifest
            .clone();
        assert_eq!(manifest.source_ref.unwrap().kind, "t3_code");

        let one = vec![snapshot_entry("/snap/one#t", "hi")];
        seed("t3_code", "/snap/one", one.clone());
        seed("claude", "/snap/one", one);
        let commit = |kind: &str| {
            let preview = preview_kind(shared, kind, "/snap/one");
            let stage = shared
                .stage_import(v1::StageImportRequest {
                    meta: meta(v1::Target::default(), 1),
                    manifest_ref: preview.result.clone(),
                    duplicate_policy: None,
                })
                .unwrap();
            assert_eq!(stage.phase, COMPLETED);
            shared
                .commit_import(v1::CommitImportRequest {
                    meta: meta(v1::Target::default(), 2),
                    manifest_ref: preview.result,
                })
                .unwrap()
        };
        let t3 = commit("t3_code");
        let claude = commit("claude_code");
        assert_ne!(t3.result, claude.result);
        let again = preview_kind(shared, "umcode", "/snap/one");
        assert_eq!(
            import_items(shared, &again)[0].disposition,
            Some(v1::ImportItemDisposition::Duplicate as i32)
        );
        let codex = {
            seed(
                "codex",
                "/snap/one",
                vec![snapshot_entry("/snap/one#t", "hi")],
            );
            preview_kind(shared, "codex_cli", "/snap/one")
        };
        assert_eq!(
            import_items(shared, &codex)[0].disposition,
            Some(v1::ImportItemDisposition::New as i32)
        );
    }

    #[test]
    fn snapshot_previews_reject_denylisted_and_empty_sources() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        inject_seed_import_source(
            &mut shared.world.lock(),
            "codex".into(),
            "/snap/auth.json".into(),
            "fp".into(),
            String::new(),
            vec![snapshot_entry("/snap/auth.json", "x")],
        )
        .unwrap();
        let denied = preview_kind(&backend.shared, "codex", "/snap/auth.json");
        assert_eq!(
            outcome(&denied).1,
            Some(v1::IssueCode::InvalidArgument as i32)
        );
        inject_seed_import_source(
            &mut shared.world.lock(),
            "codex".into(),
            "/snap/empty".into(),
            "fp".into(),
            String::new(),
            Vec::new(),
        )
        .unwrap();
        let empty = preview_kind(&backend.shared, "codex", "/snap/empty");
        assert_eq!(
            outcome(&empty).1,
            Some(v1::IssueCode::InvalidArgument as i32)
        );
    }

    fn turns_entry(path: &str, turns: usize, text: &str) -> String {
        let turns: Vec<_> = (0..turns)
            .map(|_| serde_json::json!({"assistant": false, "text": text}))
            .collect();
        serde_json::json!({"source_path": path, "turns": turns}).to_string()
    }

    fn previewed_paths(
        shared: &Shared,
        kind: &str,
        path: &str,
        entries: Vec<String>,
    ) -> Vec<String> {
        inject_seed_import_source(
            &mut shared.world.lock(),
            kind.into(),
            path.into(),
            "fp".into(),
            String::new(),
            entries,
        )
        .unwrap();
        let preview = preview_kind(shared, kind, path);
        import_items(shared, &preview)
            .into_iter()
            .map(|item| item.source_path)
            .collect()
    }

    #[test]
    fn snapshot_previews_mirror_turn_byte_and_path_caps() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        let turns = (0..3)
            .map(|i| turns_entry(&format!("/snap/turns#t{i}"), 2_000, "hi"))
            .collect();
        assert_eq!(
            previewed_paths(shared, "codex", "/snap/turns", turns),
            vec![
                "/snap/turns#t0",
                "/snap/turns#t1",
                "/snap/turns#skipped:turn_limit:1"
            ]
        );

        let chunk = "x".repeat(MAX_TURN_BYTES);
        let mut wide: Vec<String> = (0..3)
            .map(|i| turns_entry(&format!("/snap/wide#w{i}"), 15, &chunk))
            .collect();
        wide.push(
            serde_json::json!({"source_path": "/snap/wide#late", "skipped": true}).to_string(),
        );
        assert_eq!(
            previewed_paths(shared, "claude", "/snap/wide", wide),
            vec![
                "/snap/wide#w0",
                "/snap/wide#w1",
                "/snap/wide#skipped:preview_bytes_limit:2"
            ],
            "items after the byte cap closes are counted, never kept"
        );

        let long = format!("/snap/long#{}", "p".repeat(2_000));
        let paths = previewed_paths(
            shared,
            "t3",
            "/snap/long",
            vec![snapshot_entry(&long, "hi")],
        );
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("#skipped:path_too_long"));
        assert_eq!(paths[0].len(), MAX_ITEM_SOURCE_PATH_BYTES);
    }
}
