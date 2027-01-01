use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};

use super::world::{AgentRec, MissionRec, Row, World, bump, ref_id, ref_rev, ts};
use super::{Committed, Ctx, Rejection, Shared, issue, revision_conflict};
use crate::client::{ArtifactStream, MAX_UPLOAD_ARTIFACT_BYTES};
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
    "**/*.akd",
    "**/*.akdesign",
    "**/*.fig",
    "**/akdesign.toml",
    "**/ui/**",
    "**/components/**",
];
const OWNER_PRINCIPAL: &str = "owner";
const MAX_WAIVER_REASON_BYTES: usize = 1024;
const MANIFESTS: &str = "imports";
const ITEMS: &str = "import_items";
const PROJECTS: &str = "projects";
const MISSIONS: &str = "missions";
const AGENTS: &str = "agent";
const MCP_SERVERS: &str = "mcp_servers";
const THREADS: &str = "threads";
const TRANSCRIPT: &str = "transcript";
const REPO_BINDING_KIND: &str = "repo_binding";
const DIR_BINDING_KIND: &str = "dir_binding";
const IMPORTED_WORKSPACE_KIND: &str = "imported_workspace";
const IMPORT_THREAD_PREFIX: &str = "import-";
const IMPORT_AUTHOR_PREFIX: &str = "import:v1:";

/// A simulated native design file on disk.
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
    item_kind: Option<String>,
    title: Option<String>,
    detail: Option<String>,
    project_key: Option<String>,
    message_count: Option<u32>,
    workspace_root: Option<String>,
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

struct ScanMetadata {
    item_kind: Option<String>,
    title: Option<String>,
    detail: Option<String>,
    project_key: Option<String>,
    message_count: Option<u32>,
}

fn infer_scan_metadata(
    source_path: &str,
    turns: &[SessionTurn],
    explicit_kind: Option<String>,
    explicit_title: Option<String>,
    explicit_detail: Option<String>,
    explicit_project_key: Option<String>,
    explicit_message_count: Option<u32>,
) -> ScanMetadata {
    if source_path.contains("#skipped:") {
        return ScanMetadata {
            item_kind: None,
            title: explicit_title,
            detail: explicit_detail,
            project_key: explicit_project_key,
            message_count: None,
        };
    }
    let kind = explicit_kind.unwrap_or_else(|| {
        if source_path.contains("#mcp:") || source_path.starts_with("mcp:") {
            "mcp_server".to_owned()
        } else if source_path.contains("#project:") || source_path.starts_with("project:") {
            "project".to_owned()
        } else if source_path.contains("#setting:")
            || source_path.starts_with("preferences:")
            || source_path.starts_with("preference:")
        {
            "preferences".to_owned()
        } else {
            "thread".to_owned()
        }
    });
    let title = explicit_title.unwrap_or_else(|| {
        if let Some((_, rest)) = source_path.rsplit_once("#mcp:") {
            rest.to_owned()
        } else if let Some(rest) = source_path.strip_prefix("mcp:") {
            rest.to_owned()
        } else if let Some((_, rest)) = source_path.rsplit_once("#project:") {
            rest.to_owned()
        } else if let Some(rest) = source_path.strip_prefix("project:") {
            rest.to_owned()
        } else if let Some((_, rest)) = source_path.rsplit_once("#thread:") {
            rest.to_owned()
        } else if let Some(rest) = source_path.strip_prefix("thread:") {
            rest.to_owned()
        } else if let Some((_, rest)) = source_path.rsplit_once('#') {
            rest.to_owned()
        } else {
            Path::new(source_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(source_path)
                .to_owned()
        }
    });
    let message_count = explicit_message_count.or_else(|| {
        if kind == "thread" {
            Some(turns.len() as u32)
        } else {
            None
        }
    });
    let detail = explicit_detail.or_else(|| match kind.as_str() {
        "thread" => Some(format!("{} messages", turns.len())),
        "mcp_server" => Some("MCP server definition".to_owned()),
        "project" => Some(
            source_path
                .split('#')
                .next()
                .unwrap_or(source_path)
                .to_owned(),
        ),
        _ => None,
    });
    let project_key = explicit_project_key.or_else(|| {
        if kind == "project" {
            Some(title.clone())
        } else {
            None
        }
    });
    ScanMetadata {
        item_kind: Some(kind),
        title: Some(title),
        detail,
        project_key,
        message_count,
    }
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
    let explicit_kind = value
        .get("item_kind")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let explicit_title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let explicit_detail = value
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let explicit_project_key = value
        .get("project_key")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let explicit_message_count = value
        .get("message_count")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as u32);
    let ScanMetadata {
        item_kind,
        title,
        detail,
        project_key,
        message_count,
    } = infer_scan_metadata(
        &source_path,
        &turns,
        explicit_kind,
        explicit_title,
        explicit_detail,
        explicit_project_key,
        explicit_message_count,
    );
    let workspace_root = value
        .get("workspace_root")
        .and_then(serde_json::Value::as_str)
        .filter(|_| matches!(item_kind.as_deref(), Some("project" | "thread")))
        .map(str::to_owned);
    let non_turn_entity = matches!(item_kind.as_deref(), Some("project" | "mcp_server"));
    let skipped = value
        .get("skipped")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(turns.is_empty() && !non_turn_entity);
    Some(ScanItem {
        source_path,
        skipped,
        turns,
        item_kind,
        title,
        detail,
        project_key,
        message_count,
        workspace_root,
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
        let turns = parse_session(&source.item_ids)?;
        let ScanMetadata {
            item_kind,
            title,
            detail,
            project_key,
            message_count,
        } = infer_scan_metadata(path, &turns, None, None, None, None, None);
        vec![ScanItem {
            source_path: path.to_owned(),
            skipped: false,
            turns,
            item_kind,
            title,
            detail,
            project_key,
            message_count,
            workspace_root: None,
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
                item_kind: None,
                title: None,
                detail: None,
                project_key: None,
                message_count: None,
                workspace_root: None,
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
                item_kind: None,
                title: None,
                detail: None,
                project_key: None,
                message_count: None,
                workspace_root: None,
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
    Dir,
    Session,
    T3Code,
    ClaudeCode,
    Codex,
}

impl SourceKind {
    fn parse(kind: &str) -> Option<Self> {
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

    fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Dir => "dir",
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

#[derive(Debug, Clone)]
pub(crate) struct DocSection {
    pub slug: String,
    pub heading: String,
    pub level: u8,
    pub byte_start: usize,
    pub byte_len: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredDoc {
    pub id: String,
    pub rel_path: String,
    pub kind: v1::DocKind,
    pub title: String,
    pub summary: String,
    pub owns_paths: Vec<String>,
    pub tags: Vec<String>,
    pub last_verified_commit: Option<String>,
    pub body: String,
    pub sections: Vec<DocSection>,
    pub sha256: String,
    pub revision: u64,
    pub stale: bool,
    pub stale_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredTabBinding {
    pub binding_id: String,
    pub actor_id: String,
    pub mission_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub frame_id: String,
    pub document_id: String,
    pub origin: String,
    pub attachment: v1::BrowserTabAttachment,
    pub approval: v1::ExternalOriginApproval,
    pub created_at_ms: i64,
    pub revoked_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredBridgeToken {
    pub expires_at_ms: i64,
    pub revoked: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredScope {
    pub revision: u64,
    pub scope: v1::LeadScope,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StoredWaveMeta {
    pub armed: bool,
    pub member_count: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredLaneWitness {
    pub head_sha: String,
    pub diffstat: String,
    pub tests_passed: u64,
    pub tests_failed: u64,
    pub record: v1::RedBeforeGreen,
}

#[derive(Debug, Default)]
pub(crate) struct PlanWave4State {
    /// Keyed by `root/normalized_path`.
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
    pub(crate) docs: BTreeMap<(String, String), StoredDoc>,
    pub(crate) doc_tombstones: BTreeMap<(String, String), u64>,
    pub(crate) artifact_blobs: BTreeMap<String, Vec<u8>>,
    pub(crate) tab_bindings: BTreeMap<String, StoredTabBinding>,
    pub(crate) origin_changed: BTreeMap<(String, String, String, String), String>,
    pub(crate) consumed_browser_approvals: BTreeSet<String>,
    pub(crate) bridge_tokens: BTreeMap<String, StoredBridgeToken>,
    pub(crate) scopes: BTreeMap<(String, String), StoredScope>,
    pub(crate) wave_meta: BTreeMap<String, StoredWaveMeta>,
    pub(crate) removed_watchers: BTreeMap<String, String>,
    pub(crate) push_tokens: BTreeSet<String>,
    pub(crate) resource_fences: BTreeMap<String, u64>,
    pub(crate) lane_witnesses: BTreeMap<String, Vec<StoredLaneWitness>>,
    pub(crate) archived_pr_threads: BTreeMap<(String, String), Vec<v1::ReviewThread>>,
    pub(crate) archived_pr_guide: BTreeMap<(String, String), Vec<v1::GuideEntry>>,
    pub(crate) mission_runtime_modes: BTreeMap<String, i32>,
    pub(crate) agent_runtime_modes: BTreeMap<String, (i32, i32)>,
    pub(crate) role_configs: BTreeMap<String, String>,
    pub(crate) review_approved_version: BTreeMap<String, u64>,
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
    /// The design file at `rel` under `root`.
    fn design_file(&self, root: &str, rel: &str) -> Option<&DesignFile> {
        self.design_files
            .get(&normalize_root(&format!("{root}/{rel}")))
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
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

    /// Whether `agent_id` was given another node than `node_id` that is not done yet.
    pub(crate) fn owns_other_running_node(&self, agent_id: &str, node_id: &str) -> bool {
        self.nodes.iter().any(|(id, other)| {
            id != node_id && other.node.owner == agent_id && other.launched && !other.done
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
        if self.owns_other_running_node(agent_id, node_id) {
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
            SourceKind::Repo | SourceKind::Dir => {
                self.plan_w4.project_roots.values().any(|root| root == path)
            }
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

    fn copied_item_paths_for_source(
        &self,
        kind: SourceKind,
        source_root: &str,
    ) -> BTreeSet<String> {
        self.plan_w4
            .imports
            .values()
            .filter(|row| {
                row.state == ImportState::Committed && row.kind == kind && row.path == source_root
            })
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

    fn create_import_project(&mut self, path: &str, binding_kind: &str) -> (v1::Ref, Vec<v1::Ref>) {
        let id = self.next_project_id();
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .to_owned();
        let project_ref = self.r(PROJECTS, &id, 1);
        let project = v1::Project {
            r#ref: Some(project_ref.clone()),
            name,
            workspace_ref: Some(self.r(binding_kind, path, 0)),
            created_at: ts(self.now),
            settings: None,
        };
        self.projects.insert(id.clone(), project.clone());
        self.plan_w4
            .project_roots
            .insert(id.clone(), path.to_owned());
        self.emit(Change::Project(project));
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

    fn create_import_project_named(
        &mut self,
        name: &str,
        path: &str,
        binding_kind: &str,
        keep_both: bool,
    ) -> (v1::Ref, Option<v1::Ref>) {
        if !keep_both
            && let Some((existing_id, _)) = self
                .plan_w4
                .project_roots
                .iter()
                .find(|(_, root)| root.as_str() == path)
            && let Some(proj) = self.projects.get(existing_id)
        {
            let r = proj
                .r#ref
                .clone()
                .unwrap_or_else(|| self.r(PROJECTS, existing_id, 1));
            return (r, None);
        }
        let id = self.next_project_id();
        let project_ref = self.r(PROJECTS, &id, 1);
        let project = v1::Project {
            r#ref: Some(project_ref.clone()),
            name: name.to_owned(),
            workspace_ref: Some(self.r(binding_kind, path, 0)),
            created_at: ts(self.now),
            settings: None,
        };
        self.projects.insert(id.clone(), project.clone());
        self.plan_w4
            .project_roots
            .insert(id.clone(), path.to_owned());
        self.emit(Change::Project(project));
        (project_ref.clone(), Some(project_ref))
    }

    fn create_import_mission(
        &mut self,
        import_id: &str,
        project_id: &str,
        title: &str,
        turns: &[SessionTurn],
    ) -> (v1::Ref, Vec<v1::Ref>) {
        let mission_id = self.next_id("mission");
        let root_id = self.next_id("agent");
        let thread_id = format!("thread-{root_id}");
        let turn_id = format!("turn-{root_id}-01");
        let stages_ref = self.r("stage", &format!("stage-{mission_id}-build"), 1);
        let mission = v1::Mission {
            r#ref: Some(self.r("mission", &mission_id, 1)),
            project_id: project_id.to_owned(),
            root_id: root_id.clone(),
            title: title.to_owned(),
            stage_ref: Some(stages_ref.clone()),
            pause_phase: Some(v1::PausePhase::Live as i32),
            counts: Some(v1::AgentCounts {
                waiting: 1,
                ..Default::default()
            }),
            request_count: 0,
            stale_since: None,
            archived: false,
            title_locked_by_user: false,
            last_title_regeneration_at_ms: 0,
            target_folders: Vec::new(),
            owner_epoch: 1,
        };
        self.missions.insert(
            mission_id.clone(),
            MissionRec {
                mission: mission.clone(),
                owner_epoch: 1,
                execution_environment_id: self.env_id.clone(),
                checkpoint: None,
            },
        );
        let root_agent = v1::Agent {
            r#ref: Some(self.r(AGENTS, &root_id, 1)),
            parent_id: None,
            thread_id: thread_id.clone(),
            title: "Coordinator".to_owned(),
            role_key: "coordinator".to_owned(),
            state: Some(v1::AgentState::Waiting as i32),
            overlay: None,
            pin_ref: None,
            stage_ref: Some(stages_ref),
            child_count: 0,
            wave_id: None,
            execution_environment_id: self.env_id.clone(),
        };
        self.agents.insert(
            root_id.clone(),
            AgentRec {
                agent: root_agent.clone(),
                mission_id: mission_id.clone(),
                depth: 0,
                ordinal: 0,
                current_turn: turn_id.clone(),
                recovery_paused: false,
                explicit_stop: false,
                turn_generation: 1,
                turn_settled: true,
                context_generation: 0,
            },
        );
        self.labels.insert(mission_id.clone(), title.to_owned());
        self.emit(Change::Mission(mission));
        self.emit(Change::Agent(root_agent));

        let copy_ref = self.r(MISSIONS, &mission_id, 1);
        let mut created = vec![copy_ref.clone(), self.r(AGENTS, &root_id, 1)];
        let quoted = |value: &str| serde_json::Value::from(value).to_string();
        let author_id = format!(
            "{IMPORT_AUTHOR_PREFIX}{{\"import_id\":{},\"creator\":{},\"mission_id\":{},\"scrubbed\":{}}}",
            quoted(import_id),
            quoted(OWNER_PRINCIPAL),
            quoted(&mission_id),
            !turns.is_empty(),
        );
        for (index, turn) in turns.iter().enumerate() {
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
                    text: turn.text.clone(),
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
        (copy_ref, created)
    }

    fn create_import_mcp_server(
        &mut self,
        raw_key: &str,
        label: &str,
        keep_both: bool,
    ) -> (v1::Ref, Option<v1::Ref>) {
        let base_key = if raw_key.trim().is_empty() {
            "mcp".to_owned()
        } else {
            raw_key.trim().to_owned()
        };
        let key = if self.mcp_servers.contains_key(&base_key) {
            if !keep_both {
                return (self.r(MCP_SERVERS, &base_key, 1), None);
            }
            format!("{base_key}-{}", self.next_id("mcp"))
        } else {
            base_key
        };
        let server_ref = self.r(MCP_SERVERS, &key, 1);
        self.mcp_servers.insert(
            key.clone(),
            v1::McpServer {
                r#ref: Some(server_ref.clone()),
                server_key: key.clone(),
                label: if label.trim().is_empty() {
                    key.clone()
                } else {
                    label.to_owned()
                },
                transport_key: "stdio".to_owned(),
                state: Some(v1::McpServerState::Disabled as i32),
                tool_count: 0,
                config_ref: Some(self.r("mcp_server_config", &key, 1)),
            },
        );
        self.emit(Change::Invalidated(server_ref.clone()));
        (server_ref.clone(), Some(server_ref))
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
            SourceKind::Repo | SourceKind::Dir => {
                let project_id = if copy.kind == MANIFESTS {
                    row.created
                        .iter()
                        .find(|r| r.kind == PROJECTS)
                        .map(|r| r.id.as_str())
                        .unwrap_or(copy.id.as_str())
                } else {
                    copy.id.as_str()
                };
                let missions = self
                    .missions
                    .values()
                    .filter(|m| m.mission.project_id == project_id)
                    .count() as u64;
                if missions > 0 {
                    return Err(gate(missions));
                }
                let root = direct_import_root(row)?;
                if self
                    .plan_w4
                    .project_roots
                    .get(project_id)
                    .map(String::as_str)
                    != Some(root)
                {
                    return Err(gate(1));
                }
                self.plan_w4.project_roots.remove(project_id);
                self.projects.remove(project_id);
                self.emit(Change::Deleted(self.r(PROJECTS, project_id, 0)));
            }
            SourceKind::Session => {
                let thread_id = if copy.kind == MANIFESTS {
                    row.items
                        .iter()
                        .find_map(|item| {
                            item.copy_ref
                                .as_ref()
                                .filter(|c| c.kind == THREADS)
                                .map(|c| c.id.as_str())
                        })
                        .unwrap_or(copy.id.as_str())
                } else {
                    copy.id.as_str()
                };
                let present = self
                    .transcript
                    .values()
                    .filter(|item| item.thread_id == thread_id)
                    .count();
                if present != row.created.len() {
                    return Err(gate(1));
                }
                for created in &row.created {
                    self.transcript.remove(&created.id);
                    self.emit(Change::Deleted(self.r(TRANSCRIPT, &created.id, 0)));
                }
            }
            SourceKind::T3Code | SourceKind::ClaudeCode | SourceKind::Codex => {
                let created_missions: HashSet<&str> = row
                    .created
                    .iter()
                    .filter(|r| r.kind == MISSIONS)
                    .map(|r| r.id.as_str())
                    .collect();
                for created in &row.created {
                    if created.kind == PROJECTS {
                        let blocking = self
                            .missions
                            .values()
                            .filter(|m| {
                                m.mission.project_id == created.id
                                    && !created_missions.contains(ref_id(&m.mission.r#ref))
                            })
                            .count() as u64;
                        if blocking > 0 {
                            return Err(gate(blocking));
                        }
                    }
                }
                for created in &row.created {
                    match created.kind.as_str() {
                        TRANSCRIPT => {
                            self.transcript.remove(&created.id);
                            self.emit(Change::Deleted(self.r(TRANSCRIPT, &created.id, 0)));
                        }
                        AGENTS => {
                            self.agents.remove(&created.id);
                            self.emit(Change::Deleted(self.r(AGENTS, &created.id, 0)));
                        }
                        MISSIONS => {
                            self.missions.remove(&created.id);
                            self.labels.remove(&created.id);
                            self.emit(Change::Deleted(self.r("mission", &created.id, 0)));
                        }
                        MCP_SERVERS => {
                            self.mcp_servers.remove(&created.id);
                            self.emit(Change::Deleted(self.r("mcp_server", &created.id, 0)));
                        }
                        PROJECTS => {
                            self.plan_w4.project_roots.remove(&created.id);
                            self.projects.remove(&created.id);
                            self.emit(Change::Deleted(self.r(PROJECTS, &created.id, 0)));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
}

/// The folder a Repo or Dir preview showed; it is committed at that folder and no other.
fn direct_import_root(row: &ImportRow) -> Result<&str, Rejection> {
    let item = row.items.first();
    item.and_then(|item| item.workspace_root.as_deref())
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))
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
                    .map(|(index, item)| {
                        let disposition = snapshot_disposition(item, &copied);
                        v1::ImportItem {
                            r#ref: Some(w.r(ITEMS, &format!("{id}:{index:06}"), 1)),
                            manifest_id: id.clone(),
                            source_path: item.source_path.clone(),
                            disposition: Some(disposition as i32),
                            copy_ref: None,
                            item_kind: item.item_kind.clone(),
                            title: item.title.clone(),
                            detail: item.detail.clone(),
                            project_key: item.project_key.clone(),
                            message_count: item.message_count,
                            selected: Some(disposition != v1::ImportItemDisposition::Skipped),
                            workspace_root: item.workspace_root.clone(),
                            updated_at: None,
                            verified_existing_copy: None,
                        }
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
                    workspace_root: matches!(kind, SourceKind::Repo | SourceKind::Dir)
                        .then(|| path.clone()),
                    source_path: path,
                    disposition: Some(disposition as i32),
                    copy_ref: None,
                    selected: Some(true),
                    ..Default::default()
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
            let selected_filter: Option<HashSet<&str>> = (!req.selected_item_ids.is_empty())
                .then(|| req.selected_item_ids.iter().map(String::as_str).collect());
            if row.kind.is_snapshot() {
                let copied = w.copied_item_paths(row.kind);
                let scanned = snapshot_items(&row.path, &source)?;
                let scanned = paired(&row, &scanned)?;
                for (item, scanned) in row.items.iter_mut().zip(scanned) {
                    let base = snapshot_disposition(scanned, &copied);
                    let item_id = ref_id(&item.r#ref);
                    if base == v1::ImportItemDisposition::Skipped {
                        item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                        item.selected = Some(false);
                    } else if let Some(filter) = selected_filter.as_ref()
                        && !filter.contains(item_id)
                    {
                        item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                        item.selected = Some(false);
                    } else {
                        item.disposition = Some(base as i32);
                        item.selected = Some(true);
                    }
                }
                row.manifest.duplicate_count = duplicate_items(&row.items);
                let id = ref_id(&row.manifest.r#ref).to_owned();
                return Ok(w.save_import(&id, row));
            }
            let duplicate = w.import_has_copy(row.kind, &row.path);
            let base = if duplicate {
                v1::ImportItemDisposition::Duplicate
            } else {
                v1::ImportItemDisposition::New
            };
            for item in &mut row.items {
                let item_id = ref_id(&item.r#ref);
                if let Some(filter) = selected_filter.as_ref()
                    && !filter.contains(item_id)
                {
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                    item.selected = Some(false);
                } else {
                    item.disposition = Some(base as i32);
                    item.selected = Some(true);
                }
            }
            row.manifest.duplicate_count = duplicate_items(&row.items);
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
                let same_source_copied = w.copied_item_paths_for_source(row.kind, &row.path);
                let scanned = snapshot_items(&row.path, &source)?;
                let scanned = paired(&row, &scanned)?;
                let mut created = Vec::new();
                let mut project_ids: HashMap<String, String> = HashMap::new();
                let mut first_copy: Option<v1::Ref> = None;
                let mut eligible = vec![false; row.items.len()];
                for (index, (item, scanned)) in row.items.iter_mut().zip(scanned).enumerate() {
                    let is_selected = item.selected != Some(false);
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                    item.copy_ref = None;
                    item.verified_existing_copy = None;
                    if is_selected && !scanned.skipped {
                        if !keep_both && copied.contains(&item.source_path) {
                            if same_source_copied.contains(&item.source_path) {
                                item.verified_existing_copy = Some(true);
                            }
                        } else {
                            eligible[index] = true;
                        }
                    }
                }
                for (index, (item, scanned)) in row.items.iter_mut().zip(scanned).enumerate() {
                    if !eligible[index] || item.item_kind.as_deref() != Some("project") {
                        continue;
                    }
                    let name = item
                        .title
                        .clone()
                        .or_else(|| scanned.title.clone())
                        .unwrap_or_else(|| item.source_path.clone());
                    let (binding_kind, workspace_id) = match &item.workspace_root {
                        Some(root) => (REPO_BINDING_KIND, root.clone()),
                        None => {
                            let key = item.project_key.as_deref().unwrap_or(&item.source_path);
                            let id = format!("{}:{key}", row.kind.as_str());
                            (IMPORTED_WORKSPACE_KIND, id)
                        }
                    };
                    let (proj_ref, maybe_created) = w.create_import_project_named(
                        &name,
                        &workspace_id,
                        binding_kind,
                        keep_both,
                    );
                    if let Some(created_ref) = maybe_created {
                        created.push(created_ref);
                    }
                    if let Some(key) = item.project_key.as_ref() {
                        project_ids.insert(key.clone(), proj_ref.id.clone());
                    }
                    project_ids.insert(name, proj_ref.id.clone());
                    item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
                    item.copy_ref = Some(proj_ref.clone());
                    if first_copy.is_none() {
                        first_copy = Some(proj_ref);
                    }
                }
                let mut fallback_project_id: Option<String> = row
                    .mission_id
                    .as_deref()
                    .and_then(|m| w.missions.get(m))
                    .map(|m| m.mission.project_id.clone())
                    .or_else(|| w.projects.keys().next().cloned());
                for (index, (item, scanned)) in row.items.iter_mut().zip(scanned).enumerate() {
                    if !eligible[index] {
                        continue;
                    }
                    match item.item_kind.as_deref() {
                        Some("project") => {}
                        Some("mcp_server" | "mcp") => {
                            let raw_key = item
                                .source_path
                                .rsplit_once("#mcp:")
                                .map(|(_, k)| k)
                                .or(item.title.as_deref())
                                .unwrap_or("mcp");
                            let label = item.title.as_deref().unwrap_or(raw_key);
                            let (mcp_ref, maybe_created) =
                                w.create_import_mcp_server(raw_key, label, keep_both);
                            if let Some(created_ref) = maybe_created {
                                created.push(created_ref);
                            }
                            item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
                            item.copy_ref = Some(mcp_ref.clone());
                            if first_copy.is_none() {
                                first_copy = Some(mcp_ref);
                            }
                        }
                        _ => {
                            let proj_id = item
                                .project_key
                                .as_deref()
                                .and_then(|k| project_ids.get(k).cloned())
                                .or_else(|| fallback_project_id.clone())
                                .unwrap_or_else(|| {
                                    let name = Path::new(&row.path)
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("Imported");
                                    let (proj_ref, maybe_created) = w.create_import_project_named(
                                        name,
                                        &row.path,
                                        REPO_BINDING_KIND,
                                        false,
                                    );
                                    if let Some(created_ref) = maybe_created {
                                        created.push(created_ref);
                                    }
                                    fallback_project_id = Some(proj_ref.id.clone());
                                    proj_ref.id
                                });
                            let title = item
                                .title
                                .clone()
                                .or_else(|| scanned.title.clone())
                                .unwrap_or_else(|| format!("Imported thread {}", index + 1));
                            let (mission_ref, mission_created) =
                                w.create_import_mission(&id, &proj_id, &title, &scanned.turns);
                            created.extend(mission_created);
                            item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
                            item.copy_ref = Some(mission_ref.clone());
                            if first_copy.is_none() {
                                first_copy = Some(mission_ref);
                            }
                        }
                    }
                }
                row.created = created;
                let committed = w.save_import(&id, row);
                return Ok(Committed {
                    phase: v1::ReceiptPhase::Completed,
                    revision: committed.revision,
                    result: first_copy.or(committed.result),
                });
            }
            let existing_copy = w.import_has_copy(row.kind, &row.path) && !keep_both;
            if existing_copy || row.items.iter().all(|item| item.selected == Some(false)) {
                for item in &mut row.items {
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                    item.verified_existing_copy = existing_copy.then_some(true);
                }
                return Ok(w.save_import(&id, row));
            }
            let (copy, created) = match row.kind {
                SourceKind::Repo => {
                    w.create_import_project(direct_import_root(&row)?, REPO_BINDING_KIND)
                }
                SourceKind::Dir => {
                    w.create_import_project(direct_import_root(&row)?, DIR_BINDING_KIND)
                }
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
                .filter(|c| {
                    matches!(
                        c.kind.as_str(),
                        PROJECTS | THREADS | MISSIONS | MCP_SERVERS | MANIFESTS
                    ) && !c.id.is_empty()
                })
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let mut row = w
                .plan_w4
                .imports
                .values()
                .find(|row| {
                    row.state == ImportState::Committed
                        && ((copy.kind == MANIFESTS && ref_id(&row.manifest.r#ref) == copy.id)
                            || row.items.iter().any(|item| {
                                item.copy_ref
                                    .as_ref()
                                    .is_some_and(|c| c.kind == copy.kind && c.id == copy.id)
                            }))
                })
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            row.advance(ctx.expected_revision, ImportState::Removed)?;
            for created in &row.created {
                let current = match created.kind.as_str() {
                    PROJECTS => w.projects.get(&created.id).map(|p| ref_rev(&p.r#ref)),
                    TRANSCRIPT => w.transcript.get(&created.id).map(|t| ref_rev(&t.r#ref)),
                    MISSIONS => w
                        .missions
                        .get(&created.id)
                        .map(|m| ref_rev(&m.mission.r#ref)),
                    AGENTS => w.agents.get(&created.id).map(|a| ref_rev(&a.agent.r#ref)),
                    MCP_SERVERS => w.mcp_servers.get(&created.id).map(|s| ref_rev(&s.r#ref)),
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

    pub(crate) fn seed_previewed_import(
        &mut self,
        id: &str,
        kind_str: &str,
        path: &str,
        fingerprint: &str,
        mut items: Vec<v1::ImportItem>,
        source_entries: Vec<String>,
    ) -> bool {
        if self.plan_w4.imports.contains_key(id) {
            return false;
        }
        let Some(kind) = SourceKind::parse(kind_str) else {
            return false;
        };
        for (index, item) in items.iter_mut().enumerate() {
            item.r#ref = Some(self.r(ITEMS, &format!("{id}:{index:06}"), 1));
            item.manifest_id = id.to_owned();
        }
        self.plan_w4.import_sources.insert(
            (kind.as_str().to_owned(), path.to_owned()),
            ImportSource {
                fingerprint: fingerprint.to_owned(),
                item_ids: source_entries,
            },
        );
        let row = ImportRow {
            kind,
            path: path.to_owned(),
            state: ImportState::Previewed,
            manifest: v1::ImportManifest {
                r#ref: Some(self.r(MANIFESTS, id, 1)),
                source_ref: Some(self.r(kind.as_str(), path, 0)),
                status: Some(ImportState::Previewed.status() as i32),
                item_count: items.len() as u64,
                duplicate_count: duplicate_items(&items),
                created_at: ts(self.now),
            },
            items,
            duplicate_policy: None,
            fingerprint: fingerprint.to_owned(),
            created: Vec::new(),
            mission_id: None,
        };
        self.plan_w4.imports.insert(id.to_owned(), row);
        true
    }
}

pub(crate) fn inject_seed_design_file(
    w: &mut World,
    path: String,
    content_digest: String,
    valid_json: bool,
) -> Result<(), ClientError> {
    if !path.starts_with('/') {
        return Err(ClientError::InvalidArgument(format!(
            "design file path must be absolute: {path}"
        )));
    }
    w.plan_w4.design_files.insert(
        normalize_root(&path),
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

// --- DocsService, ArtifactService, BrowserService ---

const DOCS_MAX_BODY_BYTES: usize = 64 * 1024;
const DOCS_LEAF_TOKEN_CAP: u64 = 1_500;
const DOCS_READ_BODY_TOKEN_CAP: u64 = 1_200;
const DOCS_FOR_FILES_CAP: usize = 32;
const DOCS_SEARCH_LIMIT: u32 = 10;
const DOCS_DEFAULT_PAGE: u32 = 50;
const DOCS_MAX_PAGE: u32 = 200;
const DOCS_MAX_PATH_DEPTH: usize = 16;
const DOCS_MAX_QUERY_TERMS: usize = 16;
const VERIFY_MANIFEST_MEDIA_TYPE: &str = "application/vnd.akort.verify-manifest+json";
const MAX_UPLOAD_MEDIA_TYPE_BYTES: usize = 256;
const MAX_UPLOAD_FILENAME_BYTES: usize = 512;
const MAX_UPLOAD_SCOPE_ID_BYTES: usize = 256;
const MAX_ARTIFACT_ID_BYTES: usize = 256;
const DEFAULT_BRIDGE_TTL_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_BRIDGE_TTL_SECS: u64 = 365 * 24 * 60 * 60;
const BINDING_REF_KIND: &str = "tab_binding";
const BINDING_REVISION: u64 = 1;
const UNBOUND_REVISION: u64 = 2;

fn doc_token_estimate(bytes: usize) -> u64 {
    (bytes / 4) as u64
}

fn doc_kind_from_str(raw: &str) -> Option<v1::DocKind> {
    Some(match raw {
        "overview" => v1::DocKind::Overview,
        "domain" => v1::DocKind::Domain,
        "invariant" => v1::DocKind::Invariant,
        "decision" => v1::DocKind::Decision,
        "runbook" => v1::DocKind::Runbook,
        "external" => v1::DocKind::External,
        _ => return None,
    })
}

fn valid_doc_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_doc_commit(commit: &str) -> bool {
    (4..=64).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_doc_rel_path(raw: &str) -> Result<String, Rejection> {
    if raw.is_empty() || raw.len() > 512 {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.len() > DOCS_MAX_PATH_DEPTH
        || parts
            .iter()
            .any(|p| p.is_empty() || p.starts_with('.') || p.contains(['\0', '\\', ':']))
    {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let name = parts.last().copied().unwrap_or_default();
    if name.len() <= 3 || !name.ends_with(".md") {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(raw.to_owned())
}

fn normalize_doc_owned_path(raw: &str) -> Result<String, Rejection> {
    let trimmed = raw.strip_suffix("/**").unwrap_or(raw).trim_end_matches('/');
    let ok = !trimmed.is_empty()
        && !trimmed.starts_with('/')
        && !trimmed.contains(['*', '?', '[', '\0', '\\'])
        && trimmed
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if ok {
        Ok(trimmed.to_owned())
    } else {
        Err(issue(v1::IssueCode::InvalidArgument))
    }
}

fn parse_frontmatter_list(raw: &str) -> Result<Vec<String>, Rejection> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|item| {
            let item = item.trim();
            if item.is_empty() || item.contains(['[', ']', '"', '\'']) {
                Err(issue(v1::IssueCode::InvalidArgument))
            } else {
                Ok(item.to_owned())
            }
        })
        .collect()
}

fn slugify_heading(heading: &str) -> String {
    let mut slug = String::new();
    for ch in heading.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 64 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "section".into()
    } else {
        slug.into()
    }
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let rest = &line[hashes..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    (!text.is_empty()).then_some((hashes as u8, text))
}

fn parse_doc_sections(body: &str, title: &str) -> Vec<DocSection> {
    let mut starts: Vec<(usize, u8, String)> = Vec::new();
    let mut fence: Option<&str> = None;
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        let indented = trimmed.len() - trimmed.trim_start_matches(' ').len();
        let lead = trimmed.trim_start_matches(' ');
        if indented <= 3 {
            let marker = ["```", "~~~"].into_iter().find(|m| lead.starts_with(m));
            match (fence, marker) {
                (None, Some(m)) => fence = Some(m),
                (Some(open), Some(m)) if open == m => fence = None,
                (None, None) if indented == 0 => {
                    if let Some((level, text)) = parse_atx_heading(trimmed) {
                        starts.push((offset, level, text.to_owned()));
                    }
                }
                _ => {}
            }
        }
        offset += line.len();
    }
    let first = starts.first().map_or(body.len(), |s| s.0);
    let has_intro = !body[..first].trim().is_empty();
    if has_intro {
        starts.insert(0, (0, 1, title.to_owned()));
    }
    let mut emitted: HashSet<String> = HashSet::new();
    let mut sections = Vec::with_capacity(starts.len());
    for (i, (start, level, heading)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(body.len(), |next| next.0);
        let base = if i == 0 && has_intro {
            "intro".to_owned()
        } else {
            slugify_heading(heading)
        };
        let slug = (1..)
            .map(|n| {
                if n == 1 {
                    base.clone()
                } else {
                    format!("{base}-{n}")
                }
            })
            .find(|candidate| !emitted.contains(candidate))
            .unwrap_or_default();
        emitted.insert(slug.clone());
        sections.push(DocSection {
            slug,
            heading: heading.clone(),
            level: *level,
            byte_start: *start,
            byte_len: end - start,
        });
    }
    sections
}

fn validate_doc_bytes(bytes: &[u8], rel_path: String) -> Result<StoredDoc, Rejection> {
    const KEYS: [&str; 7] = [
        "id",
        "kind",
        "title",
        "summary",
        "owns_paths",
        "tags",
        "last_verified_commit",
    ];
    if bytes.len() > DOCS_MAX_BODY_BYTES {
        return Err(issue(v1::IssueCode::SliceTooLarge));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let rest = text
        .strip_prefix("---\n")
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    let close = rest
        .find("\n---\n")
        .map(|at| (at, at + 5))
        .or_else(|| {
            rest.strip_suffix("\n---")
                .map(|head| (head.len(), rest.len()))
        })
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    let (front, body) = (&rest[..close.0], &rest[close.1..]);
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in front.split('\n') {
        if line.contains('\r') {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
        let key = key.trim();
        if !KEYS.contains(&key) || fields.insert(key, value.trim()).is_some() {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
    }
    if KEYS.iter().any(|k| !fields.contains_key(*k)) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let id = fields["id"];
    if !valid_doc_id(id) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let kind =
        doc_kind_from_str(fields["kind"]).ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    if kind == v1::DocKind::External {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let (title, summary) = (fields["title"], fields["summary"]);
    if title.is_empty() || summary.is_empty() {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let mut owns_paths = parse_frontmatter_list(fields["owns_paths"])?
        .iter()
        .map(|p| normalize_doc_owned_path(p))
        .collect::<Result<Vec<_>, _>>()?;
    owns_paths.sort();
    owns_paths.dedup();
    let tags = parse_frontmatter_list(fields["tags"])?;
    let last_verified_commit = match fields["last_verified_commit"] {
        "" => None,
        commit if valid_doc_commit(commit) => Some(commit.to_ascii_lowercase()),
        _ => return Err(issue(v1::IssueCode::InvalidArgument)),
    };
    if kind != v1::DocKind::Overview && doc_token_estimate(body.len()) > DOCS_LEAF_TOKEN_CAP {
        return Err(issue(v1::IssueCode::SliceTooLarge));
    }
    Ok(StoredDoc {
        id: id.to_owned(),
        rel_path,
        kind,
        title: title.to_owned(),
        summary: summary.to_owned(),
        owns_paths,
        tags,
        last_verified_commit,
        sections: parse_doc_sections(body, title),
        body: body.to_owned(),
        sha256: sha256_hex(bytes),
        revision: 0,
        stale: false,
        stale_files: Vec::new(),
    })
}

impl StoredDoc {
    fn to_meta(&self) -> v1::DocMeta {
        v1::DocMeta {
            id: self.id.clone(),
            kind: Some(self.kind as i32),
            title: self.title.clone(),
            summary: self.summary.clone(),
            owns_paths: self.owns_paths.clone(),
            tags: self.tags.clone(),
            last_verified_commit: self.last_verified_commit.clone().unwrap_or_default(),
            stale: self.stale,
            stale_files: self.stale_files.clone(),
            token_estimate: doc_token_estimate(self.body.len()),
            revision: self.revision,
            rel_path: self.rel_path.clone(),
        }
    }
}

fn docs_page(window: Option<&v1::Window>, max: u32, default: u32) -> R<(u32, u64)> {
    let request = window.and_then(|w| w.page.as_ref());
    let size = request.map_or(0, |p| p.page_size);
    let limit = if size == 0 { default } else { size.min(max) };
    let offset = match request.map(|p| p.page_token.as_str()).unwrap_or_default() {
        "" => 0,
        token => token
            .parse()
            .map_err(|_| ClientError::InvalidPageCut("ISSUE_CODE_INVALID_ARGUMENT".into()))?,
    };
    Ok((limit, offset))
}

fn docs_page_info(offset: u64, returned: usize, has_more: bool) -> v1::PageInfo {
    v1::PageInfo {
        next_page_token: if has_more {
            (offset + returned as u64).to_string()
        } else {
            String::new()
        },
        has_more,
        total_count_hint: None,
    }
}

fn doc_kind_filter(kind: Option<i32>) -> R<Option<v1::DocKind>> {
    kind.map(|raw| {
        v1::DocKind::try_from(raw)
            .map_err(|_| ClientError::InvalidPageCut("ISSUE_CODE_INVALID_ARGUMENT".into()))
    })
    .transpose()
}

fn docs_target_project(w: &World, target: Option<&v1::Target>) -> R<String> {
    let target =
        target.ok_or_else(|| ClientError::InvalidPageCut("ISSUE_CODE_INVALID_ARGUMENT".into()))?;
    if !target.environment_id.is_empty() && target.environment_id != w.env_id {
        return Err(ClientError::NotFound(format!(
            "environment {}",
            target.environment_id
        )));
    }
    if let Some(p) = target.project_id.as_deref().filter(|p| !p.is_empty()) {
        return Ok(p.to_owned());
    }
    if let Some(mission_id) = target.mission_id.as_deref().filter(|m| !m.is_empty())
        && let Some(project) = w
            .missions
            .get(mission_id)
            .map(|m| m.mission.project_id.as_str())
            .filter(|p| !p.is_empty())
    {
        return Ok(project.to_owned());
    }
    Err(ClientError::InvalidPageCut(
        "ISSUE_CODE_INVALID_ARGUMENT".into(),
    ))
}

fn docs_command_project(w: &World, target: &v1::Target) -> Result<String, Rejection> {
    if let Some(p) = target.project_id.as_deref().filter(|p| !p.is_empty()) {
        return Ok(p.to_owned());
    }
    if let Some(mission_id) = target.mission_id.as_deref().filter(|m| !m.is_empty())
        && let Some(project) = w
            .missions
            .get(mission_id)
            .map(|m| m.mission.project_id.as_str())
            .filter(|p| !p.is_empty())
    {
        return Ok(project.to_owned());
    }
    Err(issue(v1::IssueCode::InvalidArgument))
}

fn require_docs_root(w: &World, project_id: &str) -> Result<String, Rejection> {
    w.plan_w4
        .project_roots
        .get(project_id)
        .cloned()
        .ok_or_else(|| {
            Box::new(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                blockers: Some(v1::Ref {
                    kind: "next_step".into(),
                    id: "owner must bind repo".into(),
                    ..Default::default()
                }),
                blocker_count: Some(1),
                ..Default::default()
            })
        })
}

fn candidate_doc_prefixes(paths: &[String]) -> R<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for raw in paths {
        let norm = normalize_doc_owned_path(raw)
            .map_err(|_| ClientError::InvalidPageCut("ISSUE_CODE_INVALID_ARGUMENT".into()))?;
        let mut cur = norm.as_str();
        loop {
            out.insert(cur.to_owned());
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent,
                None => break,
            }
        }
    }
    Ok(out)
}

fn bounded_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

fn validate_upload_req(request: &v1::UploadArtifactRequest) -> R<()> {
    if request.data.len() > MAX_UPLOAD_ARTIFACT_BYTES {
        return Err(ClientError::Transport(
            "ResourceExhausted: artifact exceeds the 16 MiB upload cap".into(),
        ));
    }
    let media_type = &request.media_type;
    let token =
        |part: &str| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control());
    let well_formed = media_type.len() <= MAX_UPLOAD_MEDIA_TYPE_BYTES
        && media_type
            .split_once('/')
            .is_some_and(|(ty, sub)| token(ty) && token(sub) && !sub.contains('/'));
    if !well_formed || media_type == VERIFY_MANIFEST_MEDIA_TYPE {
        return Err(ClientError::InvalidArgument(
            "media_type must be a 1..=256 byte type/subtype".into(),
        ));
    }
    let filename = &request.filename;
    if !bounded_text(filename, MAX_UPLOAD_FILENAME_BYTES)
        || filename.contains(['/', '\\'])
        || filename.contains("..")
    {
        return Err(ClientError::InvalidArgument(
            "filename must be a <=512 byte bare name".into(),
        ));
    }
    for scope in [&request.thread_id, &request.mission_id] {
        if scope
            .as_deref()
            .is_some_and(|id| !bounded_text(id, MAX_UPLOAD_SCOPE_ID_BYTES))
        {
            return Err(ClientError::InvalidArgument(
                "thread_id and mission_id must be <=256 non-control bytes".into(),
            ));
        }
    }
    Ok(())
}

// --- BrowserService helpers ---

fn canonical_browser_origin(origin: &str) -> String {
    let lower = origin.to_ascii_lowercase();
    if let Some(host) = lower.strip_prefix("https://") {
        return format!("https://{}", host.strip_suffix(":443").unwrap_or(host));
    }
    if let Some(host) = lower.strip_prefix("http://") {
        return format!("http://{}", host.strip_suffix(":80").unwrap_or(host));
    }
    lower
}

fn bare_browser_origin(raw: &str) -> Option<String> {
    akort_proto::validate_browser_origin("origin", raw).ok()?;
    Some(canonical_browser_origin(raw))
}

fn canonical_browser_destination(raw: &str) -> Option<(String, String)> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || !c.is_ascii())
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let origin = bare_browser_origin(&format!("{scheme}://{authority}"))?;
    let path = if tail.starts_with('/') { "" } else { "/" };
    Some((format!("{origin}{path}{tail}"), origin))
}

fn resolved_browser_origin(raw: &str, binding_origin: &str) -> Option<String> {
    let relative = raw.is_empty() || (raw.starts_with(['/', '?', '#']) && !raw.starts_with("//"));
    if relative && !raw.contains('\\') && !raw.chars().any(char::is_control) {
        return Some(binding_origin.to_owned());
    }
    canonical_browser_destination(raw)
        .map(|(_, origin)| origin)
        .or_else(|| bare_browser_origin(raw))
}

fn browser_tool_is_mutating(tool: v1::BrowserTool) -> bool {
    matches!(
        tool,
        v1::BrowserTool::Navigate
            | v1::BrowserTool::JavascriptTool
            | v1::BrowserTool::FormInput
            | v1::BrowserTool::Computer
            | v1::BrowserTool::UploadImage
            | v1::BrowserTool::TabsCreate
            | v1::BrowserTool::ResizeWindow
    )
}

fn browser_tool_wire_name(tool: v1::BrowserTool) -> &'static str {
    tool.as_str_name()
}

fn browser_string_arg(
    arguments: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> R<Option<String>> {
    match arguments.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(ClientError::InvalidArgument(format!(
            "arguments.{key} must be a string"
        ))),
    }
}

fn browser_reject_conflicts(
    arguments: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
    expected: &str,
    binding_origin: &str,
) -> R<()> {
    for key in keys {
        if let Some(raw) = browser_string_arg(arguments, key)?
            && resolved_browser_origin(&raw, binding_origin).as_deref() != Some(expected)
        {
            return Err(ClientError::InvalidArgument(format!(
                "arguments.{key} conflicts with the call's destination origin"
            )));
        }
    }
    Ok(())
}

fn normalize_browser_destination(
    tool: v1::BrowserTool,
    binding_origin: &str,
    arguments: &mut serde_json::Map<String, serde_json::Value>,
) -> R<Option<String>> {
    use v1::BrowserTool as T;
    let bare_target = |args: &serde_json::Map<String, serde_json::Value>| -> R<Option<String>> {
        browser_string_arg(args, "target_origin")?
            .map(|raw| {
                bare_browser_origin(&raw).ok_or_else(|| {
                    ClientError::InvalidArgument(
                        "arguments.target_origin must be a bare http(s) origin".into(),
                    )
                })
            })
            .transpose()
    };
    match tool {
        T::Navigate | T::TabsCreate => {
            const EXTRA: [&str; 3] = ["target_origin", "origin", "href"];
            let Some(raw) = browser_string_arg(arguments, "url")? else {
                if tool == T::Navigate {
                    return Err(ClientError::InvalidArgument(
                        "arguments.url is required for navigate".into(),
                    ));
                }
                if EXTRA.iter().any(|key| arguments.contains_key(*key)) {
                    return Err(ClientError::InvalidArgument(
                        "tabs_create takes its destination only from arguments.url".into(),
                    ));
                }
                return Ok(None);
            };
            let (url, target) = canonical_browser_destination(&raw).ok_or_else(|| {
                ClientError::InvalidArgument(
                    "arguments.url must be an absolute http(s) URL without credentials".into(),
                )
            })?;
            browser_reject_conflicts(arguments, &EXTRA, &target, binding_origin)?;
            for key in EXTRA {
                arguments.remove(key);
            }
            arguments.insert("url".into(), url.into());
            Ok(Some(target))
        }
        T::JavascriptTool => {
            const EXTRA: [&str; 3] = ["url", "origin", "href"];
            let target = bare_target(arguments)?;
            let expected = target.as_deref().unwrap_or(binding_origin);
            browser_reject_conflicts(arguments, &EXTRA, expected, binding_origin)?;
            for key in EXTRA {
                arguments.remove(key);
            }
            if let Some(target) = &target {
                arguments.insert("target_origin".into(), target.clone().into());
            }
            Ok(target)
        }
        T::FormInput | T::Computer | T::UploadImage | T::ResizeWindow => {
            let target = bare_target(arguments)?;
            let expected = target.as_deref().unwrap_or(binding_origin);
            browser_reject_conflicts(
                arguments,
                &["url", "origin", "href"],
                expected,
                binding_origin,
            )?;
            if let Some(target) = &target {
                arguments.insert("target_origin".into(), target.clone().into());
            }
            Ok(target)
        }
        _ => Ok(None),
    }
}

impl StoredTabBinding {
    fn to_wire(&self, env_id: &str) -> v1::BrowserTabBinding {
        let rev = if self.revoked_at_ms.is_some() {
            UNBOUND_REVISION
        } else {
            BINDING_REVISION
        };
        v1::BrowserTabBinding {
            r#ref: Some(v1::Ref {
                kind: BINDING_REF_KIND.to_owned(),
                id: self.binding_id.clone(),
                revision: rev,
                environment_id: env_id.to_owned(),
            }),
            actor_id: self.actor_id.clone(),
            mission_id: self.mission_id.clone(),
            profile_id: self.profile_id.clone(),
            tab_id: self.tab_id.clone(),
            frame_id: self.frame_id.clone(),
            document_id: self.document_id.clone(),
            origin: self.origin.clone(),
            attachment: Some(self.attachment as i32),
            external_origin_approval: Some(self.approval as i32),
        }
    }

    fn identity_mismatch(&self, other: &v1::BrowserTabBinding) -> Option<&'static str> {
        [
            ("actor_id", &self.actor_id, &other.actor_id),
            ("mission_id", &self.mission_id, &other.mission_id),
            ("profile_id", &self.profile_id, &other.profile_id),
            ("tab_id", &self.tab_id, &other.tab_id),
            ("frame_id", &self.frame_id, &other.frame_id),
            ("document_id", &self.document_id, &other.document_id),
        ]
        .into_iter()
        .find(|(_, a, b)| a != b)
        .map(|(field, _, _)| field)
    }
}

fn browser_tool_error(
    code: &str,
    message: impl Into<String>,
) -> v1::browser_tool_response::Outcome {
    v1::browser_tool_response::Outcome::Error(v1::BrowserToolError {
        code: code.to_owned(),
        message: message.into(),
    })
}

fn browser_body_binding(
    request: &v1::OwnerRequest,
) -> Option<(&v1::BrowserOriginApprovalBody, &str)> {
    let Some(v1::owner_request::Body::BrowserOrigin(body)) = &request.body else {
        return None;
    };
    let id = body.binding.as_ref()?.r#ref.as_ref()?.id.as_str();
    Some((body, id))
}

impl World {
    pub(crate) fn live_plan_adoption(&self, node_id: &str) -> Option<v1::PlanAdoption> {
        let mission_id = &self.nodes.get(node_id)?.mission_id;
        let record = self.live_adoption(node_id, mission_id)?;
        Some(v1::PlanAdoption {
            agent_id: record.agent_id.clone(),
            node_id: node_id.to_owned(),
            adopted_at_sha: String::new(),
            dirty_snapshot_ref: None,
            adopted_at: None,
        })
    }

    fn retire_tab_binding(&mut self, binding_id: &str) {
        let now_ms = self.now.timestamp_millis();
        if let Some(row) = self.plan_w4.tab_bindings.get_mut(binding_id)
            && row.revoked_at_ms.is_none()
        {
            row.revoked_at_ms = Some(now_ms);
        }
        let open_ids: Vec<String> = self
            .requests
            .iter()
            .filter(|(_, req)| {
                req.resolution.is_none()
                    && browser_body_binding(req).is_some_and(|(_, id)| id == binding_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let now = self.now;
        for req_id in open_ids {
            let source = if let Some(req) = self.requests.get_mut(&req_id) {
                bump(&mut req.r#ref);
                req.resolution = Some(v1::RequestResolution {
                    actor_id: OWNER_PRINCIPAL.to_owned(),
                    device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
                    resolved_at: ts(now),
                    answer: Some(v1::RequestAnswer {
                        answer: Some(v1::request_answer::Answer::Approval(
                            v1::ApprovalDecision::Deny as i32,
                        )),
                    }),
                });
                let cloned = req.clone();
                let source = req.source_id.clone();
                self.emit(Change::OwnerRequest(cloned));
                Some(source)
            } else {
                None
            };
            if let Some(source) = source {
                let still_blocked = self
                    .requests
                    .values()
                    .any(|r| r.source_id == source && r.blocking && r.resolution.is_none());
                let needs_you = self
                    .agents
                    .get(&source)
                    .is_some_and(|a| a.agent.state == Some(v1::AgentState::NeedsYou as i32));
                if needs_you && !still_blocked {
                    self.update_agent(&source, |rec| {
                        rec.agent.state = Some(v1::AgentState::Running as i32);
                    });
                } else if let Some(mission) = self.agent_mission(&source) {
                    self.refresh_mission(&mission);
                }
            }
        }
    }
}

impl Shared {
    pub(crate) fn set_project_repo(&self, req: v1::SetProjectRepoRequest) -> R<v1::Receipt> {
        self.command("set_project_repo", &req, req.meta.as_ref(), |w, _| {
            if req.project_id.is_empty() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if !w.projects.contains_key(&req.project_id) {
                return Err(issue(v1::IssueCode::NotFound));
            }
            let requested = Path::new(&req.repo_root);
            if !requested.is_absolute() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let root = std::fs::canonicalize(requested)
                .map(|root| crate::projects::strip_windows_verbatim(&root))
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            if !root.join(".git").exists() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let canonical = root
                .to_str()
                .filter(|root| akort_proto::is_repo_root_path(root))
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?
                .to_owned();
            w.plan_w4
                .project_roots
                .insert(req.project_id.clone(), canonical.clone());
            if let Some(project) = w.projects.get_mut(&req.project_id) {
                if let Some(ws) = project
                    .workspace_ref
                    .as_mut()
                    .filter(|ws| matches!(ws.kind.as_str(), REPO_BINDING_KIND | DIR_BINDING_KIND))
                {
                    ws.kind = REPO_BINDING_KIND.to_owned();
                    ws.id = canonical;
                }
                bump(&mut project.r#ref);
                let emitted = project.clone();
                w.emit(Change::Project(emitted));
            }
            Ok(Committed::completed(w.r(
                "project_repo_binding",
                &req.project_id,
                0,
            )))
        })
    }

    pub(crate) fn docs_upsert(&self, req: v1::DocsUpsertRequest) -> R<v1::Receipt> {
        self.command("docs_upsert", &req, req.meta.as_ref(), |w, ctx| {
            let project = docs_command_project(w, &ctx.target)?;
            let _root = require_docs_root(w, &project)?;
            let rel = parse_doc_rel_path(&req.rel_path)?;
            let mut doc = validate_doc_bytes(&req.body, rel.clone())?;
            let key = (project.clone(), rel.clone());
            let existing = w.plan_w4.docs.get(&key).cloned();
            let tombstone = w.plan_w4.doc_tombstones.get(&key).copied().unwrap_or(0);
            let current = existing.as_ref().map_or(tombstone, |d| d.revision);
            if req.expected_revision != current {
                return Err(revision_conflict(current));
            }
            let clash = w
                .plan_w4
                .docs
                .iter()
                .find(|((p, r), d)| p == &project && d.id == doc.id && r != &rel)
                .is_some();
            if clash {
                let mut rej = issue(v1::IssueCode::InvalidArgument);
                rej.winner = Some(w.r("project_doc", &doc.id, 0));
                return Err(rej);
            }
            if let Some(prev) = &existing
                && prev.sha256 == doc.sha256
                && prev.id == doc.id
            {
                return Ok(Committed::completed(w.r("project_doc", &doc.id, current)));
            }
            let revision = current + 1;
            doc.revision = revision;
            let doc_id = doc.id.clone();
            w.plan_w4.docs.insert(key.clone(), doc);
            w.plan_w4.doc_tombstones.remove(&key);
            Ok(Committed::completed(w.r("project_doc", &doc_id, revision)))
        })
    }

    pub(crate) fn docs_mark_verified(&self, req: v1::DocsMarkVerifiedRequest) -> R<v1::Receipt> {
        self.command("docs_mark_verified", &req, req.meta.as_ref(), |w, ctx| {
            let project = docs_command_project(w, &ctx.target)?;
            if !valid_doc_id(&req.doc_id) || !valid_doc_commit(&req.commit) {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let _root = require_docs_root(w, &project)?;
            let key = w
                .plan_w4
                .docs
                .iter()
                .find(|((p, _), d)| p == &project && d.id == req.doc_id)
                .map(|(k, _)| k.clone())
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            let doc = w
                .plan_w4
                .docs
                .get_mut(&key)
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            doc.last_verified_commit = Some(req.commit.to_ascii_lowercase());
            doc.stale = false;
            doc.stale_files.clear();
            let rev = doc.revision;
            Ok(Committed::completed(w.r("project_doc", &req.doc_id, rev)))
        })
    }

    pub(crate) fn docs_rebuild_index(&self, req: v1::DocsRebuildIndexRequest) -> R<v1::Receipt> {
        self.command("docs_rebuild_index", &req, req.meta.as_ref(), |w, ctx| {
            let project = docs_command_project(w, &ctx.target)?;
            let _root = require_docs_root(w, &project)?;
            let indexed = w.plan_w4.docs.keys().filter(|(p, _)| p == &project).count() as u64;
            Ok(Committed::completed(w.r("docs_index", &project, indexed)))
        })
    }

    pub(crate) fn docs_index(&self, req: v1::DocsIndexRequest) -> R<v1::DocsIndexResponse> {
        let w = self.world.lock();
        let window = req.window.as_ref();
        let project = docs_target_project(&w, window.and_then(|win| win.target.as_ref()))?;
        let (limit, offset) = docs_page(window, DOCS_MAX_PAGE, DOCS_DEFAULT_PAGE)?;
        let kind = doc_kind_filter(req.kind)?;
        let mut rows: Vec<v1::DocMeta> = w
            .plan_w4
            .docs
            .iter()
            .filter(|((p, _), d)| p == &project && kind.is_none_or(|k| d.kind == k))
            .map(|(_, d)| d.to_meta())
            .collect();
        rows.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let start = (offset as usize).min(rows.len());
        let remaining = &rows[start..];
        let has_more = remaining.len() > limit as usize;
        let page_rows = remaining
            .iter()
            .take(limit as usize)
            .cloned()
            .collect::<Vec<_>>();
        Ok(v1::DocsIndexResponse {
            page: Some(docs_page_info(offset, page_rows.len(), has_more)),
            rows: page_rows,
            at: None,
        })
    }

    pub(crate) fn docs_for_files(
        &self,
        req: v1::DocsForFilesRequest,
    ) -> R<v1::DocsForFilesResponse> {
        let w = self.world.lock();
        let project = docs_target_project(&w, req.target.as_ref())?;
        let mut matched: Vec<&StoredDoc> = if req.paths.is_empty() {
            w.plan_w4
                .docs
                .iter()
                .filter(|((p, _), d)| p == &project && d.kind == v1::DocKind::Invariant)
                .map(|(_, d)| d)
                .collect()
        } else {
            let prefixes = candidate_doc_prefixes(&req.paths)?;
            w.plan_w4
                .docs
                .iter()
                .filter(|((p, _), d)| {
                    p == &project && d.owns_paths.iter().any(|own| prefixes.contains(own))
                })
                .map(|(_, d)| d)
                .collect()
        };
        matched.sort_by(|a, b| {
            (a.kind != v1::DocKind::Invariant)
                .cmp(&(b.kind != v1::DocKind::Invariant))
                .then_with(|| a.id.cmp(&b.id))
        });
        let truncated = matched.len() > DOCS_FOR_FILES_CAP;
        let rows = matched
            .into_iter()
            .take(DOCS_FOR_FILES_CAP)
            .map(StoredDoc::to_meta)
            .collect();
        Ok(v1::DocsForFilesResponse { rows, truncated })
    }

    pub(crate) fn docs_search(&self, req: v1::DocsSearchRequest) -> R<v1::DocsSearchResponse> {
        let w = self.world.lock();
        let window = req.window.as_ref();
        let project = docs_target_project(&w, window.and_then(|win| win.target.as_ref()))?;
        let (limit, offset) = docs_page(window, DOCS_SEARCH_LIMIT, DOCS_SEARCH_LIMIT)?;
        let kind = doc_kind_filter(req.kind)?;
        let terms: Vec<String> = req
            .query
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
            .take(DOCS_MAX_QUERY_TERMS)
            .map(|t| t.chars().take(64).collect::<String>().to_ascii_lowercase())
            .collect();
        if terms.is_empty() {
            return Ok(v1::DocsSearchResponse {
                rows: Vec::new(),
                page: Some(docs_page_info(offset, 0, false)),
                at: None,
            });
        }
        let mut hits: Vec<(f64, v1::DocSectionHit)> = Vec::new();
        for ((p, _), doc) in &w.plan_w4.docs {
            if p != &project || kind.is_some_and(|k| doc.kind != k) {
                continue;
            }
            for section in &doc.sections {
                let text = &doc.body[section.byte_start..section.byte_start + section.byte_len];
                let heading_lc = section.heading.to_ascii_lowercase();
                let text_lc = text.to_ascii_lowercase();
                if !terms
                    .iter()
                    .all(|term| heading_lc.contains(term) || text_lc.contains(term))
                {
                    continue;
                }
                let mut score = 0.0f64;
                for term in &terms {
                    score += heading_lc.matches(term).count() as f64 * 4.0;
                    score += text_lc.matches(term).count() as f64;
                }
                let snippet = text.trim().chars().take(120).collect::<String>();
                hits.push((
                    score,
                    v1::DocSectionHit {
                        doc_id: doc.id.clone(),
                        rel_path: doc.rel_path.clone(),
                        heading: section.heading.clone(),
                        snippet,
                        score,
                        section_slug: section.slug.clone(),
                        token_estimate: doc_token_estimate(section.byte_len),
                    },
                ));
            }
        }
        hits.sort_by(|(sa, a), (sb, b)| {
            sb.total_cmp(sa)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
                .then_with(|| a.section_slug.cmp(&b.section_slug))
        });
        let start = (offset as usize).min(hits.len());
        let remaining = &hits[start..];
        let has_more = remaining.len() > limit as usize;
        let rows = remaining
            .iter()
            .take(limit as usize)
            .map(|(_, h)| h.clone())
            .collect::<Vec<_>>();
        Ok(v1::DocsSearchResponse {
            page: Some(docs_page_info(offset, rows.len(), has_more)),
            rows,
            at: None,
        })
    }

    pub(crate) fn docs_read(&self, req: v1::DocsReadRequest) -> R<v1::DocsReadResponse> {
        let w = self.world.lock();
        let project = docs_target_project(&w, req.target.as_ref())?;
        let doc = w
            .plan_w4
            .docs
            .iter()
            .find(|((p, _), d)| p == &project && d.id == req.doc_id)
            .map(|(_, d)| d)
            .ok_or_else(|| ClientError::InvalidPageCut("ISSUE_CODE_NOT_FOUND".into()))?;
        let meta = doc.to_meta();
        let toc = || v1::DocToc {
            entries: doc
                .sections
                .iter()
                .map(|s| v1::DocTocEntry {
                    heading: s.heading.clone(),
                    level: u32::from(s.level),
                    token_estimate: doc_token_estimate(s.byte_len),
                })
                .collect(),
        };
        if req.toc_only {
            return Ok(v1::DocsReadResponse {
                meta: Some(meta),
                content: Some(v1::docs_read_response::Content::Toc(toc())),
            });
        }
        let range = match req.section.as_deref() {
            None => 0..doc.body.len(),
            Some(wanted) => {
                let at = doc
                    .sections
                    .iter()
                    .position(|s| s.slug == wanted || s.heading.eq_ignore_ascii_case(wanted))
                    .ok_or_else(|| ClientError::InvalidPageCut("ISSUE_CODE_NOT_FOUND".into()))?;
                let end = doc.sections[at + 1..]
                    .iter()
                    .find(|s| s.level <= doc.sections[at].level)
                    .map_or(doc.body.len(), |s| s.byte_start);
                doc.sections[at].byte_start..end
            }
        };
        if doc_token_estimate(range.len()) > DOCS_READ_BODY_TOKEN_CAP {
            return Ok(v1::DocsReadResponse {
                meta: Some(meta),
                content: Some(v1::docs_read_response::Content::Toc(toc())),
            });
        }
        Ok(v1::DocsReadResponse {
            meta: Some(meta),
            content: Some(v1::docs_read_response::Content::Body(
                doc.body[range].to_owned(),
            )),
        })
    }

    pub(crate) fn docs_list_stale(
        &self,
        req: v1::DocsListStaleRequest,
    ) -> R<v1::DocsListStaleResponse> {
        let w = self.world.lock();
        let window = req.window.as_ref();
        let project = docs_target_project(&w, window.and_then(|win| win.target.as_ref()))?;
        let (limit, offset) = docs_page(window, DOCS_MAX_PAGE, DOCS_DEFAULT_PAGE)?;
        let mut rows: Vec<v1::DocMeta> = w
            .plan_w4
            .docs
            .iter()
            .filter(|((p, _), d)| p == &project && d.stale)
            .map(|(_, d)| d.to_meta())
            .collect();
        rows.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let start = (offset as usize).min(rows.len());
        let remaining = &rows[start..];
        let has_more = remaining.len() > limit as usize;
        let page_rows = remaining
            .iter()
            .take(limit as usize)
            .cloned()
            .collect::<Vec<_>>();
        Ok(v1::DocsListStaleResponse {
            page: Some(docs_page_info(offset, page_rows.len(), has_more)),
            rows: page_rows,
            at: None,
        })
    }

    pub(crate) fn upload_artifact(
        &self,
        req: v1::UploadArtifactRequest,
    ) -> R<v1::UploadArtifactResponse> {
        let mut w = self.world.lock();
        if let Some(target) = req.target.as_ref()
            && !target.environment_id.is_empty()
            && target.environment_id != w.env_id
        {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                target.environment_id
            )));
        }
        let target = req.target.as_ref();
        if let (Some(a), Some(b)) = (
            non_empty(&req.mission_id),
            target.and_then(|t| non_empty(&t.mission_id)),
        ) && a != b
        {
            return Err(ClientError::InvalidArgument(
                "mission_id disagrees with target.mission_id".into(),
            ));
        }
        if let (Some(a), Some(b)) = (
            non_empty(&req.thread_id),
            target.and_then(|t| non_empty(&t.thread_id)),
        ) && a != b
        {
            return Err(ClientError::InvalidArgument(
                "thread_id disagrees with target.thread_id".into(),
            ));
        }
        validate_upload_req(&req)?;
        let sha256 = sha256_hex(&req.data);
        let size_bytes = req.data.len() as u64;
        let artifact_id = w.next_id("artifact");
        let artifact_ref = w.r("artifacts", &artifact_id, 1);
        let artifact = v1::Artifact {
            r#ref: Some(artifact_ref.clone()),
            source_revision: req.filename,
            digest: format!("sha256:{sha256}"),
            media_type: req.media_type,
            size_bytes,
            author_id: OWNER_PRINCIPAL.to_owned(),
        };
        w.artifacts.insert(artifact_id.clone(), artifact);
        w.plan_w4.artifact_blobs.insert(artifact_id, req.data);
        w.emit(Change::Invalidated(artifact_ref.clone()));
        Ok(v1::UploadArtifactResponse {
            artifact_ref: Some(artifact_ref),
            sha256,
            size_bytes,
        })
    }

    pub(crate) fn fetch_artifact(&self, req: v1::FetchArtifactRequest) -> R<ArtifactStream> {
        if req.artifact_id.is_empty()
            || req.artifact_id.len() > MAX_ARTIFACT_ID_BYTES
            || req.artifact_id.chars().any(char::is_control)
        {
            return Err(ClientError::InvalidArgument(
                "artifact_id must be 1..=256 non-control bytes".into(),
            ));
        }
        if !req.expected_sha256.is_empty() {
            akort_proto::validate_sha256("expected_sha256", &req.expected_sha256)?;
        }
        let w = self.world.lock();
        if let Some(target) = req.target.as_ref()
            && !target.environment_id.is_empty()
            && target.environment_id != w.env_id
        {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                target.environment_id
            )));
        }
        let artifact = w
            .artifacts
            .get(&req.artifact_id)
            .ok_or_else(|| ClientError::NotFound(format!("artifact {}", req.artifact_id)))?;
        if artifact.size_bytes > MAX_UPLOAD_ARTIFACT_BYTES as u64 {
            return Err(ClientError::Transport(
                "ResourceExhausted: artifact exceeds maximum fetch size".into(),
            ));
        }
        let bytes = w
            .plan_w4
            .artifact_blobs
            .get(&req.artifact_id)
            .or_else(|| w.bodies.get(&req.artifact_id))
            .cloned()
            .ok_or_else(|| ClientError::NotFound(format!("artifact bytes {}", req.artifact_id)))?;
        let total_bytes = bytes.len() as u64;
        if artifact.size_bytes != 0 && artifact.size_bytes != total_bytes {
            return Err(ClientError::Transport(
                "DataLoss: artifact size mismatch".into(),
            ));
        }
        let sha256 = sha256_hex(&bytes);
        let stored_hex = artifact
            .digest
            .strip_prefix("sha256:")
            .unwrap_or(&artifact.digest);
        if !stored_hex.is_empty()
            && akort_proto::validate_sha256("digest", stored_hex).is_ok()
            && stored_hex != sha256
        {
            return Err(ClientError::Transport(
                "DataLoss: artifact digest mismatch".into(),
            ));
        }
        if !req.expected_sha256.is_empty() && req.expected_sha256 != sha256 {
            return Err(ClientError::InvalidPageCut(
                "artifact sha256 mismatch".into(),
            ));
        }
        if req.offset > total_bytes {
            return Err(ClientError::InvalidArgument(
                "offset exceeds artifact size".into(),
            ));
        }
        let mut cursor = req.offset as usize;
        let mut done = false;
        let stream = tokio_stream::iter(std::iter::from_fn(move || {
            if done {
                return None;
            }
            if cursor == bytes.len() {
                done = true;
                return Some(Ok(v1::ArtifactChunk {
                    offset: total_bytes,
                    data: Vec::new(),
                    final_chunk: true,
                    total_bytes,
                    sha256: sha256.clone(),
                }));
            }
            let end = (cursor + akort_proto::MAX_ARTIFACT_CHUNK_BYTES).min(bytes.len());
            let chunk_offset = cursor as u64;
            let data = bytes[cursor..end].to_vec();
            cursor = end;
            let final_chunk = cursor == bytes.len();
            if final_chunk {
                done = true;
            }
            Some(Ok(v1::ArtifactChunk {
                offset: chunk_offset,
                data,
                final_chunk,
                total_bytes,
                sha256: sha256.clone(),
            }))
        }));
        Ok(Box::pin(stream))
    }

    pub(crate) fn mint_bridge_token(
        &self,
        req: v1::MintBridgeTokenRequest,
    ) -> R<v1::MintBridgeTokenResponse> {
        let profile = req.profile_id.as_str();
        if profile.trim().is_empty() || profile.contains([':', '\0']) {
            return Err(ClientError::InvalidArgument(
                "profile_id must be non-empty without ':' or NUL".into(),
            ));
        }
        if req
            .ttl_secs
            .is_some_and(|ttl| ttl == 0 || u64::from(ttl) > MAX_BRIDGE_TTL_SECS)
        {
            return Err(ClientError::InvalidArgument(format!(
                "ttl_secs must be within 1..={MAX_BRIDGE_TTL_SECS}"
            )));
        }
        let receipt = self.command("mint_bridge_token", &req, req.meta.as_ref(), |w, _| {
            for token in w.plan_w4.bridge_tokens.values_mut() {
                token.revoked = true;
            }
            let ttl = req.ttl_secs.map_or(DEFAULT_BRIDGE_TTL_SECS, u64::from);
            let token_id = w.next_id("btok");
            let expires_at_ms = w.now.timestamp_millis() + (ttl as i64) * 1000;
            w.plan_w4.bridge_tokens.insert(
                token_id.clone(),
                StoredBridgeToken {
                    expires_at_ms,
                    revoked: false,
                },
            );
            Ok(Committed::completed(w.r("bridge_token", &token_id, 1)))
        })?;
        let accepted_id = (receipt.phase == Some(v1::ReceiptPhase::Completed as i32))
            .then(|| receipt.result.as_ref().map(|r| r.id.clone()))
            .flatten();
        let Some(token_id) = accepted_id else {
            return Ok(v1::MintBridgeTokenResponse {
                token_id: String::new(),
                token_path: String::new(),
                expires_at: None,
                receipt: Some(receipt),
            });
        };
        let expires_at = {
            let w = self.world.lock();
            w.plan_w4
                .bridge_tokens
                .get(&token_id)
                .and_then(|rec| DateTime::from_timestamp_millis(rec.expires_at_ms))
                .and_then(ts)
        };
        Ok(v1::MintBridgeTokenResponse {
            token_id,
            token_path: "/state/bridge.token".to_owned(),
            expires_at,
            receipt: Some(receipt),
        })
    }

    pub(crate) fn revoke_bridge_token(&self, req: v1::RevokeBridgeTokenRequest) -> R<v1::Receipt> {
        self.command("revoke_bridge_token", &req, req.meta.as_ref(), |w, _| {
            let token_id = req.token_id.trim();
            if token_id.is_empty() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let record = w
                .plan_w4
                .bridge_tokens
                .get_mut(token_id)
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            record.revoked = true;
            Ok(Committed::completed(w.r("bridge_token", token_id, 2)))
        })
    }

    pub(crate) fn bind_tab(&self, req: v1::BindTabRequest) -> R<v1::Receipt> {
        akort_proto::validate_bind_tab(&req)
            .map_err(|e| ClientError::InvalidArgument(e.to_string()))?;
        self.command("bind_tab", &req, req.meta.as_ref(), |w, _| {
            let binding = req
                .binding
                .as_ref()
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            if [
                &binding.actor_id,
                &binding.mission_id,
                &binding.profile_id,
                &binding.tab_id,
                &binding.frame_id,
                &binding.document_id,
                &binding.origin,
            ]
            .iter()
            .any(|v| v.trim().is_empty())
                || akort_client_core::estimate_tab_binding_row_bytes(binding)
                    > akort_client_core::MAX_TAB_BINDING_ROW_BYTES
            {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let attachment = akort_proto::require_enum::<v1::BrowserTabAttachment>(
                "binding.attachment",
                binding.attachment,
            )
            .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            let requested_approval = akort_proto::require_enum::<v1::ExternalOriginApproval>(
                "binding.external_origin_approval",
                binding.external_origin_approval,
            )
            .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            if matches!(
                requested_approval,
                v1::ExternalOriginApproval::Approved | v1::ExternalOriginApproval::Denied
            ) {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let origin = canonical_browser_origin(&binding.origin);
            let origin_key = (
                binding.actor_id.clone(),
                binding.mission_id.clone(),
                binding.profile_id.clone(),
                binding.tab_id.clone(),
            );
            let approval = match w.plan_w4.origin_changed.get(&origin_key) {
                Some(prior) if prior != &origin => v1::ExternalOriginApproval::Pending,
                _ => requested_approval,
            };
            let binding_id = binding
                .r#ref
                .as_ref()
                .map(|r| r.id.trim())
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| w.next_id("btb"));
            let dup = w.plan_w4.tab_bindings.values().find(|row| {
                row.binding_id == binding_id
                    || (row.revoked_at_ms.is_none()
                        && row.actor_id == binding.actor_id
                        && row.mission_id == binding.mission_id
                        && row.profile_id == binding.profile_id
                        && row.tab_id == binding.tab_id
                        && row.frame_id == binding.frame_id
                        && row.document_id == binding.document_id
                        && row.origin == origin)
            });
            if let Some(existing) = dup {
                let mut rej = issue(v1::IssueCode::RevisionConflict);
                rej.winner = Some(w.r(BINDING_REF_KIND, &existing.binding_id, BINDING_REVISION));
                return Err(rej);
            }
            w.plan_w4.tab_bindings.insert(
                binding_id.clone(),
                StoredTabBinding {
                    binding_id: binding_id.clone(),
                    actor_id: binding.actor_id.clone(),
                    mission_id: binding.mission_id.clone(),
                    profile_id: binding.profile_id.clone(),
                    tab_id: binding.tab_id.clone(),
                    frame_id: binding.frame_id.clone(),
                    document_id: binding.document_id.clone(),
                    origin,
                    attachment,
                    approval,
                    created_at_ms: w.now.timestamp_millis(),
                    revoked_at_ms: None,
                },
            );
            let r = w.r(BINDING_REF_KIND, &binding_id, BINDING_REVISION);
            w.emit(Change::Invalidated(r.clone()));
            Ok(Committed::completed(r))
        })
    }

    pub(crate) fn unbind_tab(&self, req: v1::UnbindTabRequest) -> R<v1::Receipt> {
        self.command("unbind_tab", &req, req.meta.as_ref(), |w, _| {
            let binding_id = req.binding_id.trim();
            if binding_id.is_empty() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if !w.plan_w4.tab_bindings.contains_key(binding_id) {
                return Err(issue(v1::IssueCode::NotFound));
            }
            w.retire_tab_binding(binding_id);
            let r = w.r(BINDING_REF_KIND, binding_id, UNBOUND_REVISION);
            w.emit(Change::Invalidated(r.clone()));
            Ok(Committed::completed(r))
        })
    }

    pub(crate) fn list_tab_bindings(
        &self,
        req: v1::ListTabBindingsRequest,
    ) -> R<v1::ListTabBindingsResponse> {
        let w = self.world.lock();
        let window = req.window.as_ref();
        if let Some(target) = window.and_then(|win| win.target.as_ref())
            && !target.environment_id.is_empty()
            && target.environment_id != w.env_id
        {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                target.environment_id
            )));
        }
        let mission = window
            .and_then(|win| win.target.as_ref())
            .and_then(|t| t.mission_id.as_deref())
            .filter(|id| !id.is_empty());
        let rows: Vec<Row<v1::BrowserTabBinding>> = w
            .plan_w4
            .tab_bindings
            .values()
            .filter(|row| row.revoked_at_ms.is_none())
            .filter(|row| mission.is_none_or(|m| row.mission_id == m))
            .map(|row| {
                Row::new(
                    format!("{:020}:{}", row.created_at_ms, row.binding_id),
                    row.binding_id.clone(),
                    row.to_wire(&w.env_id),
                )
            })
            .collect();
        let paged = w.page(&format!("tab_bindings|{mission:?}"), window, rows)?;
        Ok(v1::ListTabBindingsResponse {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(v1::Cursor {
                environment_id: w.env_id.clone(),
                ..Default::default()
            }),
        })
    }

    pub(crate) fn invoke_browser_tool(
        &self,
        req: v1::BrowserToolRequest,
    ) -> R<v1::BrowserToolResponse> {
        if req.call_id.trim().is_empty() {
            return Err(ClientError::InvalidArgument("call_id is required".into()));
        }
        let tool = akort_proto::require_enum::<v1::BrowserTool>("tool", req.tool)?;
        let mut binding = req
            .binding
            .ok_or_else(|| ClientError::InvalidArgument("binding is required".into()))?;
        if [
            &binding.actor_id,
            &binding.mission_id,
            &binding.profile_id,
            &binding.tab_id,
            &binding.frame_id,
            &binding.document_id,
            &binding.origin,
        ]
        .iter()
        .any(|v| v.trim().is_empty())
        {
            return Err(ClientError::InvalidArgument(
                "binding identity fields are required".into(),
            ));
        }
        akort_proto::validate_browser_origin("binding.origin", &binding.origin)?;
        akort_proto::optional_enum::<v1::BrowserTabAttachment>(
            "binding.attachment",
            binding.attachment,
        )?;
        akort_proto::optional_enum::<v1::ExternalOriginApproval>(
            "binding.external_origin_approval",
            binding.external_origin_approval,
        )?;
        let binding_id = binding
            .r#ref
            .as_ref()
            .map(|r| r.id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ClientError::InvalidArgument("binding.ref.id is required".into()))?;
        binding.origin = canonical_browser_origin(&binding.origin);
        let mut arguments = match req.arguments_json.trim() {
            "" => serde_json::Map::new(),
            raw => match serde_json::from_str::<serde_json::Value>(raw) {
                Ok(serde_json::Value::Object(map)) => map,
                _ => {
                    return Err(ClientError::InvalidArgument(
                        "arguments_json must be a JSON object".into(),
                    ));
                }
            },
        };
        let target_origin = normalize_browser_destination(tool, &binding.origin, &mut arguments)?;

        let mut w = self.world.lock();
        if let Some(target) = req.target.as_ref()
            && !target.environment_id.is_empty()
            && target.environment_id != w.env_id
        {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                target.environment_id
            )));
        }
        let Some(row) = w
            .plan_w4
            .tab_bindings
            .get(&binding_id)
            .filter(|r| r.revoked_at_ms.is_none())
            .cloned()
        else {
            return Ok(v1::BrowserToolResponse {
                call_id: req.call_id,
                outcome: Some(browser_tool_error(
                    "not_bound",
                    "browser binding is not live; bind the tab again",
                )),
                attachments: Vec::new(),
            });
        };
        if let Some(field) = row.identity_mismatch(&binding) {
            return Ok(v1::BrowserToolResponse {
                call_id: req.call_id,
                outcome: Some(browser_tool_error(
                    "identity_mismatch",
                    format!("binding {field} does not match the bound tab"),
                )),
                attachments: Vec::new(),
            });
        }
        if binding.origin != row.origin {
            w.retire_tab_binding(&row.binding_id);
            w.plan_w4.origin_changed.insert(
                (
                    row.actor_id.clone(),
                    row.mission_id.clone(),
                    row.profile_id.clone(),
                    row.tab_id.clone(),
                ),
                row.origin.clone(),
            );
            return Ok(v1::BrowserToolResponse {
                call_id: req.call_id,
                outcome: Some(browser_tool_error(
                    "identity_mismatch",
                    "binding origin changed; prior binding invalidated and fresh approval is required",
                )),
                attachments: Vec::new(),
            });
        }

        let execute_outcome = || {
            browser_tool_error(
                "tool_unavailable",
                format!(
                    "no connected browser extension host for profile {}",
                    row.profile_id
                ),
            )
        };
        if !browser_tool_is_mutating(tool) {
            return Ok(v1::BrowserToolResponse {
                call_id: req.call_id,
                outcome: Some(execute_outcome()),
                attachments: Vec::new(),
            });
        }
        if row.approval == v1::ExternalOriginApproval::Denied {
            return Ok(v1::BrowserToolResponse {
                call_id: req.call_id,
                outcome: Some(browser_tool_error(
                    "approval_denied",
                    "the owner denied this binding's origin",
                )),
                attachments: Vec::new(),
            });
        }
        let target = target_origin.unwrap_or_else(|| row.origin.clone());
        let external = target != row.origin;
        if !external && row.approval != v1::ExternalOriginApproval::Pending {
            return Ok(v1::BrowserToolResponse {
                call_id: req.call_id,
                outcome: Some(execute_outcome()),
                attachments: Vec::new(),
            });
        }

        let (mut denied, mut scope_allowed, mut once_id, mut waiting_ref) =
            (false, false, None::<String>, None::<v1::Ref>);
        for owner_req in w.requests.values() {
            let Some((body, id)) = browser_body_binding(owner_req) else {
                continue;
            };
            if id != row.binding_id || body.target_origin != target {
                continue;
            }
            let Some(resolution) = &owner_req.resolution else {
                waiting_ref.get_or_insert_with(|| owner_req.r#ref.clone().unwrap_or_default());
                continue;
            };
            let decision = match resolution.answer.as_ref().and_then(|a| a.answer.as_ref()) {
                Some(v1::request_answer::Answer::Approval(raw)) => {
                    v1::ApprovalDecision::try_from(*raw).ok()
                }
                _ => None,
            };
            match decision {
                Some(v1::ApprovalDecision::AllowScope) => scope_allowed = true,
                Some(v1::ApprovalDecision::AllowOnce) => {
                    let req_id = ref_id(&owner_req.r#ref).to_owned();
                    if body.tool == Some(tool as i32)
                        && !w.plan_w4.consumed_browser_approvals.contains(&req_id)
                        && once_id.is_none()
                    {
                        once_id = Some(req_id);
                    }
                }
                _ => denied = true,
            }
        }
        let outcome = if denied {
            if !external
                && let Some(stored) = w.plan_w4.tab_bindings.get_mut(&row.binding_id)
                && stored.approval == v1::ExternalOriginApproval::Pending
            {
                stored.approval = v1::ExternalOriginApproval::Denied;
            }
            browser_tool_error(
                "approval_denied",
                format!(
                    "the owner denied {} against {target}",
                    browser_tool_wire_name(tool)
                ),
            )
        } else if scope_allowed || once_id.is_some() {
            if let Some(req_id) = once_id {
                w.plan_w4.consumed_browser_approvals.insert(req_id);
            }
            if !external && scope_allowed {
                if let Some(stored) = w.plan_w4.tab_bindings.get_mut(&row.binding_id)
                    && stored.approval == v1::ExternalOriginApproval::Pending
                {
                    stored.approval = v1::ExternalOriginApproval::Approved;
                }
                w.plan_w4.origin_changed.remove(&(
                    row.actor_id.clone(),
                    row.mission_id.clone(),
                    row.profile_id.clone(),
                    row.tab_id.clone(),
                ));
            }
            execute_outcome()
        } else if let Some(reference) = waiting_ref {
            v1::browser_tool_response::Outcome::ApprovalRequest(reference)
        } else {
            let req_id = w.next_id("browser-origin");
            let reference = w.r("requests", &req_id, 1);
            let role = w
                .agents
                .get(&row.actor_id)
                .map(|a| a.agent.role_key.clone());
            let owner_req = v1::OwnerRequest {
                r#ref: Some(reference.clone()),
                source_id: row.actor_id.clone(),
                origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
                route_ref: Some(w.r(BINDING_REF_KIND, &row.binding_id, BINDING_REVISION)),
                blocking: true,
                created_at: ts(w.now),
                body: Some(v1::owner_request::Body::BrowserOrigin(
                    v1::BrowserOriginApprovalBody {
                        binding: Some(row.to_wire(&w.env_id)),
                        tool: Some(tool as i32),
                        target_origin: target.clone(),
                        summary: format!(
                            "{} wants to run {} against {target} from tab {} ({})",
                            row.actor_id,
                            browser_tool_wire_name(tool),
                            row.tab_id,
                            row.origin
                        ),
                    },
                )),
                resolution: None,
                source_mission_id: Some(row.mission_id.clone()),
                source_mission_title: None,
                source_agent_title: None,
                source_agent_role: role,
            };
            w.requests.insert(req_id, owner_req.clone());
            w.emit(Change::OwnerRequest(owner_req));
            let live = w.agents.get(&row.actor_id).is_some_and(|a| {
                !matches!(
                    a.agent.state.and_then(|s| v1::AgentState::try_from(s).ok()),
                    Some(v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped)
                )
            });
            if live {
                w.update_agent(&row.actor_id, |rec| {
                    rec.agent.state = Some(v1::AgentState::NeedsYou as i32);
                });
            }
            if let Some(mission_id) = w.agent_mission(&row.actor_id) {
                w.refresh_mission(&mission_id);
            }
            v1::browser_tool_response::Outcome::ApprovalRequest(reference)
        };
        Ok(v1::BrowserToolResponse {
            call_id: req.call_id,
            outcome: Some(outcome),
            attachments: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShadowBackend;
    use crate::atlas::{MISSION_LIVE, NODE_MAP_VIEW};

    fn meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(target),
            expected_revision,
            device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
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
        let path = "web/map.akd".to_owned();
        let structural = {
            let mut w = shared.world.lock();
            let project = w.missions[MISSION_LIVE].mission.project_id.clone();
            inject_set_project_root(&mut w, project, "/repo".into()).unwrap();
            inject_seed_design_file(&mut w, format!("/repo/{path}"), digest.clone(), true).unwrap();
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
        let path = "design/map.akd".to_owned();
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
            assert!(inject_seed_design_file(&mut w, path.clone(), digest.clone(), true).is_err());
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
    fn snapshot_preview_carries_only_the_workspace_root_an_entry_names() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        let entry = |id: &str, kind: &str, root: Option<&str>| {
            serde_json::json!({
                "source_path": id,
                "item_kind": kind,
                "detail": "/repos/detail",
                "workspace_root": root,
                "turns": [{"assistant": false, "text": "hello"}],
            })
            .to_string()
        };
        inject_seed_import_source(
            &mut shared.world.lock(),
            "codex".into(),
            "/src/codex-roots".into(),
            "fp-roots".into(),
            "Codex".into(),
            vec![
                entry("project", "project", Some("/repos/app")),
                entry("thread", "thread", Some("/repos/app")),
                entry("rootless", "thread", None),
                entry("server", "mcp_server", Some("/repos/app")),
            ],
        )
        .unwrap();
        let preview = shared
            .preview_import(v1::PreviewImportRequest {
                meta: meta(v1::Target::default(), 0),
                source_ref: Some(v1::Ref {
                    kind: "codex".into(),
                    id: "/src/codex-roots".into(),
                    ..Default::default()
                }),
            })
            .unwrap();
        let world = shared.world.lock();
        let roots: Vec<Option<&str>> = world.plan_w4.imports[&preview.result.unwrap().id]
            .items
            .iter()
            .map(|item| item.workspace_root.as_deref())
            .collect();
        let app = Some("/repos/app");
        assert_eq!(roots, [app, app, None, None]);
    }

    #[test]
    fn a_snapshot_project_is_committed_at_the_root_its_preview_showed() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        let entry = |key: &str, root: Option<&str>| {
            serde_json::json!({
                "source_path": format!("project:{key}"),
                "item_kind": "project",
                "title": "app",
                "detail": "/repos/detail",
                "project_key": key,
                "workspace_root": root,
            })
            .to_string()
        };
        inject_seed_import_source(
            &mut shared.world.lock(),
            "codex".into(),
            "/src/codex-commit".into(),
            "fp-commit".into(),
            "Codex".into(),
            vec![
                entry("one", Some("/repos/one")),
                entry("two", Some("/repos/two")),
                entry("three", None),
            ],
        )
        .unwrap();
        let preview = preview_kind(shared, "codex", "/src/codex-commit");
        let previewed = import_items(shared, &preview);
        let manifest = preview.result.clone();
        shared
            .stage_import(v1::StageImportRequest {
                meta: meta(v1::Target::default(), 1),
                manifest_ref: manifest.clone(),
                duplicate_policy: None,
                selected_item_ids: Vec::new(),
            })
            .unwrap();
        let committed = shared
            .commit_import(v1::CommitImportRequest {
                meta: meta(v1::Target::default(), 2),
                manifest_ref: manifest,
            })
            .unwrap();
        assert_eq!(committed.phase, COMPLETED);
        let items = import_items(shared, &preview);
        let world = shared.world.lock();
        let workspaces: Vec<v1::Ref> = items
            .iter()
            .map(|item| {
                let id = &item.copy_ref.as_ref().expect("a committed copy").id;
                world.projects[id].workspace_ref.clone().unwrap()
            })
            .collect();
        for (shown, workspace) in previewed.iter().zip(&workspaces).take(2) {
            assert_eq!(shown.workspace_root.as_ref(), Some(&workspace.id));
            assert_eq!(workspace.kind, REPO_BINDING_KIND);
        }
        assert_ne!(workspaces[0].id, workspaces[1].id, "one title, two folders");
        assert_eq!(previewed[2].workspace_root, None);
        assert_eq!(workspaces[2].kind, IMPORTED_WORKSPACE_KIND);
        assert_eq!(workspaces[2].id, "codex:three");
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
        let previewed_root = import_items(shared, &preview)[0].workspace_root.clone();
        let manifest = preview.result.clone();
        let staged = shared
            .stage_import(v1::StageImportRequest {
                meta: meta(none.clone(), 1),
                manifest_ref: manifest.clone(),
                duplicate_policy: None,
                selected_item_ids: Vec::new(),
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
        assert_eq!(previewed_root.as_deref(), Some("/src/atlas-copy"));
        let workspace = shared.world.lock().projects[&copy.id].workspace_ref.clone();
        assert_eq!(workspace.map(|w| w.id), previewed_root);

        let removed = shared
            .remove_import(v1::RemoveImportRequest {
                meta: meta(none, 3),
                copy_ref: Some(copy.clone()),
            })
            .unwrap();
        assert_eq!(outcome(&removed), (COMPLETED, None, 4));
        assert!(!shared.world.lock().projects.contains_key(&copy.id));
    }

    #[test]
    fn dir_import_previews_stages_commits_dir_binding_and_removes_its_project() {
        let (backend, _controls) = ShadowBackend::atlas();
        let shared = &backend.shared;
        inject_seed_import_source(
            &mut shared.world.lock(),
            "dir".into(),
            "/src/plain-notes".into(),
            "fp-dir-1".into(),
            "Plain notes".into(),
            Vec::new(),
        )
        .unwrap();
        let none = v1::Target::default();
        let preview = shared
            .preview_import(v1::PreviewImportRequest {
                meta: meta(none.clone(), 0),
                source_ref: Some(v1::Ref {
                    kind: "dir".into(),
                    id: "/src/plain-notes".into(),
                    ..Default::default()
                }),
            })
            .unwrap();
        assert_eq!(outcome(&preview), (COMPLETED, None, 1));
        let previewed_root = import_items(shared, &preview)[0].workspace_root.clone();
        let manifest = preview.result.clone();
        let staged = shared
            .stage_import(v1::StageImportRequest {
                meta: meta(none.clone(), 1),
                manifest_ref: manifest.clone(),
                duplicate_policy: None,
                selected_item_ids: Vec::new(),
            })
            .unwrap();
        assert_eq!(outcome(&staged), (COMPLETED, None, 2));
        let committed = shared
            .commit_import(v1::CommitImportRequest {
                meta: meta(none.clone(), 2),
                manifest_ref: manifest,
            })
            .unwrap();
        assert_eq!(committed.phase, COMPLETED);
        let copy = committed.result.clone().unwrap();
        assert_eq!(copy.kind, PROJECTS);
        let ws_ref = shared.world.lock().projects[&copy.id]
            .workspace_ref
            .clone()
            .unwrap();
        assert_eq!(ws_ref.kind, DIR_BINDING_KIND);
        assert_eq!(ws_ref.id, "/src/plain-notes");
        assert_eq!(Some(ws_ref.id), previewed_root);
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

    #[test]
    fn import_kind_aliases_are_refused() {
        let (backend, _controls) = ShadowBackend::atlas();
        for alias in ["folder", "umcode", "t3", "claude", "codex_cli"] {
            let seeded = inject_seed_import_source(
                &mut backend.shared.world.lock(),
                alias.into(),
                "/snap/alias".into(),
                "fp".into(),
                String::new(),
                Vec::new(),
            );
            assert!(
                matches!(seeded, Err(ClientError::InvalidArgument(_))),
                "{alias}"
            );
            let preview = preview_kind(&backend.shared, alias, "/snap/alias");
            assert_eq!(
                outcome(&preview),
                (REJECTED, Some(v1::IssueCode::InvalidArgument as i32), 0),
                "{alias}"
            );
        }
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
        seed("t3_code", "/snap/many", many);
        let preview = preview_kind(shared, "t3_code", "/snap/many");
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
        seed("claude_code", "/snap/one", one);
        let commit = |kind: &str| {
            let preview = preview_kind(shared, kind, "/snap/one");
            let stage = shared
                .stage_import(v1::StageImportRequest {
                    meta: meta(v1::Target::default(), 1),
                    manifest_ref: preview.result.clone(),
                    duplicate_policy: None,
                    selected_item_ids: Vec::new(),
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
        let again = preview_kind(shared, "t3_code", "/snap/one");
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
            preview_kind(shared, "codex", "/snap/one")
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
            previewed_paths(shared, "claude_code", "/snap/wide", wide),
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
            "t3_code",
            "/snap/long",
            vec![snapshot_entry(&long, "hi")],
        );
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("#skipped:path_too_long"));
        assert_eq!(paths[0].len(), MAX_ITEM_SOURCE_PATH_BYTES);
    }
}
