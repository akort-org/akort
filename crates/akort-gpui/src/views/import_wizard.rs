//! Import wizard: preview, stage and commit import manifests and their items.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use crate::components;
use crate::layout::{self, LayoutRects};
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState, Token};
use crate::v1;

const SOURCE_INPUT_KEY: &str = "import-wizard-source-path";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSourceKind {
    Repo,
    Session,
    T3Code,
    ClaudeCode,
    Codex,
}

impl ImportSourceKind {
    pub const ALL: [Self; 5] = [
        Self::Repo,
        Self::Session,
        Self::T3Code,
        Self::ClaudeCode,
        Self::Codex,
    ];

    pub fn as_ref_kind(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Session => "session",
            Self::T3Code => "t3_code",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    /// Accepts the canonical kinds and the backend aliases (`umcode`, `t3`, `claude`, `codex_cli`).
    pub fn from_ref_kind(kind: &str) -> Option<Self> {
        match kind {
            "repo" => Some(Self::Repo),
            "session" => Some(Self::Session),
            "t3_code" | "umcode" | "t3" => Some(Self::T3Code),
            "claude_code" | "claude" => Some(Self::ClaudeCode),
            "codex" | "codex_cli" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Repo => "Local repository",
            Self::Session => "Session transcript",
            Self::T3Code => "T3 Code / Umcode",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex CLI",
        }
    }

    pub fn is_snapshot(self) -> bool {
        matches!(self, Self::T3Code | Self::ClaudeCode | Self::Codex)
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Repo => "/path/to/local/repo",
            Self::Session => "/path/to/session.jsonl",
            Self::T3Code => "~/.t3/userdata",
            Self::ClaudeCode => "~/.claude",
            Self::Codex => "~/.codex",
        }
    }

    pub fn snapshot_warning(self) -> Option<&'static str> {
        None
    }

    pub fn helper_copy(self) -> &'static str {
        match self {
            Self::Repo => "Previews a local repository as a new project.",
            Self::Session => {
                "Previews a session transcript (.jsonl) before importing it into Akort."
            }
            Self::T3Code => {
                "Reads projects, threads, and MCP servers from T3 Code / Umcode in read-only mode."
            }
            Self::ClaudeCode => {
                "Reads projects, conversations, and MCP servers from Claude Code in read-only mode."
            }
            Self::Codex => {
                "Reads projects, sessions, and MCP servers from Codex CLI in read-only mode."
            }
        }
    }
}

pub const DISABLED_MCP_INERT_COPY_NOTICE: &str = "Sources are read safely in read-only mode without stopping T3 Code, Claude Code, or Codex or modifying source files. Projects, top-level threads, and MCP servers are migrated into Akort as live, continuable threads with secrets automatically scrubbed.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedImportSource {
    pub kind: ImportSourceKind,
    pub full_path: String,
    pub display_path: String,
}

fn canonical_home_dir(home: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
}

fn detect_local_sources_under(home: &Path) -> Vec<DetectedImportSource> {
    let home = canonical_home_dir(home);
    let mut found = Vec::new();
    let t3_dir = home.join(".t3").join("userdata");
    if t3_dir.join("statev2.sqlite").exists() {
        found.push(DetectedImportSource {
            kind: ImportSourceKind::T3Code,
            full_path: t3_dir.to_string_lossy().into_owned(),
            display_path: "~/.t3/userdata".to_owned(),
        });
    }
    let claude_dir = home.join(".claude");
    if claude_dir.is_dir() {
        found.push(DetectedImportSource {
            kind: ImportSourceKind::ClaudeCode,
            full_path: claude_dir.to_string_lossy().into_owned(),
            display_path: "~/.claude".to_owned(),
        });
    }
    let codex_dir = home.join(".codex");
    if codex_dir.is_dir() {
        found.push(DetectedImportSource {
            kind: ImportSourceKind::Codex,
            full_path: codex_dir.to_string_lossy().into_owned(),
            display_path: "~/.codex".to_owned(),
        });
    }
    found
}

/// Strictly read-only existence check for local T3 Code, Claude Code, and Codex installations.
pub fn detect_local_sources() -> Vec<DetectedImportSource> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    detect_local_sources_under(Path::new(&home))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportItemGroup {
    Projects,
    Threads,
    McpServers,
    Settings,
    Other,
}

impl ImportItemGroup {
    pub const ORDER: [Self; 5] = [
        Self::Projects,
        Self::Threads,
        Self::McpServers,
        Self::Settings,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Projects => "Projects",
            Self::Threads => "Threads",
            Self::McpServers => "MCP Servers",
            Self::Settings => "Settings",
            Self::Other => "Other / Files",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::Threads => "threads",
            Self::McpServers => "mcp-servers",
            Self::Settings => "settings",
            Self::Other => "other",
        }
    }
}

pub fn classify_import_item_group(item: &v1::ImportItem) -> ImportItemGroup {
    match item.item_kind.as_deref() {
        Some("project") => ImportItemGroup::Projects,
        Some("thread") => ImportItemGroup::Threads,
        Some("mcp_server" | "mcp") => ImportItemGroup::McpServers,
        Some("setting" | "settings" | "preference" | "preferences") => ImportItemGroup::Settings,
        Some(_) => ImportItemGroup::Other,
        None => {
            if is_mcp_definition_item(item) {
                ImportItemGroup::McpServers
            } else if item.source_path.starts_with("preferences:")
                || item.source_path.starts_with("preference:")
                || item.source_path.contains("#setting:")
            {
                ImportItemGroup::Settings
            } else {
                ImportItemGroup::Other
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportCapReason {
    OverLimit,
    PreviewBytesLimit,
    TurnLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedCapSummary {
    pub reason: ImportCapReason,
    pub excess: usize,
    pub label: String,
}

const SKIPPED_MARKER: &str = "#skipped:";
const MCP_MARKER: &str = "#mcp:";

/// Parses the trailing `#skipped:<reason>:<N>` cap summary a snapshot scan appends when it hits a cap.
pub fn parse_skipped_cap_summary(source_path: &str) -> Option<SkippedCapSummary> {
    let (_, suffix) = source_path.rsplit_once(SKIPPED_MARKER)?;
    let (reason, excess) = suffix.split_once(':')?;
    let excess: usize = excess.parse().ok().filter(|n| *n > 0)?;
    let (reason, label) = match reason {
        "over_limit" => (
            ImportCapReason::OverLimit,
            format!("{excess} items skipped over the 500-item preview cap"),
        ),
        "preview_bytes_limit" => (
            ImportCapReason::PreviewBytesLimit,
            format!("{excess} items skipped over the preview byte cap"),
        ),
        "turn_limit" => (
            ImportCapReason::TurnLimit,
            format!("{excess} items skipped over the turn cap"),
        ),
        _ => return None,
    };
    Some(SkippedCapSummary {
        reason,
        excess,
        label,
    })
}

pub fn item_skip_reason_label(source_path: &str) -> Option<String> {
    if let Some(summary) = parse_skipped_cap_summary(source_path) {
        let prefix = match summary.reason {
            ImportCapReason::OverLimit => "Over limit",
            ImportCapReason::PreviewBytesLimit => "Bytes limit",
            ImportCapReason::TurnLimit => "Turn limit",
        };
        return Some(format!("{prefix} (+{})", summary.excess));
    }
    let (_, suffix) = source_path.rsplit_once(SKIPPED_MARKER)?;
    match suffix {
        "path_too_long" => Some("Path too long".to_owned()),
        "record_too_large" => Some("Record too large".to_owned()),
        "too_many_turns" => Some("Too many turns".to_owned()),
        _ => None,
    }
}

pub fn is_mcp_definition_item(item: &v1::ImportItem) -> bool {
    matches!(item.item_kind.as_deref(), Some("mcp_server" | "mcp"))
        || item.source_path.contains(MCP_MARKER)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportPreviewCounts {
    pub total: usize,
    pub new: usize,
    pub duplicate: usize,
    pub skipped: usize,
    pub imported: usize,
    pub pending: usize,
    pub mcp_definitions: usize,
    pub over_limit_skipped: usize,
    pub cap_summaries: Vec<SkippedCapSummary>,
    pub hydrated: bool,
}

pub fn summarize_import_preview(
    manifest: &v1::ImportManifest,
    items: &[&v1::ImportItem],
) -> ImportPreviewCounts {
    let manifest_total = manifest.item_count as usize;
    let mut counts = ImportPreviewCounts::default();
    if items.is_empty() {
        counts.total = manifest_total;
        counts.duplicate = (manifest.duplicate_count as usize).min(manifest_total);
        counts.new = manifest_total.saturating_sub(counts.duplicate);
        return counts;
    }
    counts.hydrated = true;
    counts.total = items.len().max(manifest_total);
    for item in items {
        match item
            .disposition
            .and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok())
        {
            Some(v1::ImportItemDisposition::New) => counts.new += 1,
            Some(v1::ImportItemDisposition::Duplicate) => counts.duplicate += 1,
            Some(v1::ImportItemDisposition::Imported) => counts.imported += 1,
            Some(v1::ImportItemDisposition::Skipped) => {
                counts.skipped += 1;
                if let Some(summary) = parse_skipped_cap_summary(&item.source_path) {
                    if summary.reason == ImportCapReason::OverLimit {
                        counts.over_limit_skipped += summary.excess;
                    }
                    counts.cap_summaries.push(summary);
                }
            }
            None => counts.pending += 1,
        }
        if is_mcp_definition_item(item) {
            counts.mcp_definitions += 1;
        }
    }
    counts
}

pub fn should_show_disabled_mcp_notice(
    selected_source_kind: ImportSourceKind,
    selected_manifest: Option<&v1::ImportManifest>,
    items: &[&v1::ImportItem],
) -> bool {
    selected_source_kind.is_snapshot()
        || selected_manifest
            .and_then(|m| m.source_ref.as_ref())
            .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
            .is_some_and(ImportSourceKind::is_snapshot)
        || items.iter().any(|item| is_mcp_definition_item(item))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportWizardActions {
    pub can_stage: bool,
    pub can_commit: bool,
    pub can_cancel: bool,
    pub can_remove: bool,
    pub removable_copies: Vec<v1::Ref>,
    pub remove_ref: Option<v1::Ref>,
    pub stage_step_index: usize,
}

fn removable_copy(copy_ref: &v1::Ref) -> bool {
    matches!(
        copy_ref.kind.as_str(),
        "projects" | "missions" | "threads" | "mcp_servers" | "imports"
    ) && !copy_ref.id.is_empty()
}

pub fn available_import_actions(
    manifest: &v1::ImportManifest,
    items: &[&v1::ImportItem],
) -> ImportWizardActions {
    let status = manifest
        .status
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok());
    let mut actions = ImportWizardActions {
        can_stage: false,
        can_commit: false,
        can_cancel: false,
        can_remove: false,
        removable_copies: Vec::new(),
        remove_ref: None,
        stage_step_index: 0,
    };
    match status {
        Some(v1::ImportStatus::Previewed) => {
            actions.can_stage = true;
            actions.can_cancel = true;
        }
        Some(v1::ImportStatus::Staged) => {
            actions.can_commit = true;
            actions.can_cancel = true;
            actions.stage_step_index = 1;
        }
        Some(v1::ImportStatus::Committed) => {
            actions.stage_step_index = 2;
            for item in items {
                let Some(copy_ref) = item.copy_ref.as_ref().filter(|r| removable_copy(r)) else {
                    continue;
                };
                if !actions.removable_copies.contains(copy_ref) {
                    actions.removable_copies.push(copy_ref.clone());
                }
            }
            actions.can_remove = !actions.removable_copies.is_empty();
            if actions.can_remove {
                actions.remove_ref = manifest
                    .r#ref
                    .as_ref()
                    .filter(|r| r.kind == "imports" && !r.id.is_empty())
                    .cloned()
                    .or_else(|| actions.removable_copies.first().cloned());
            }
        }
        Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed) | None => {}
    }
    actions
}

pub fn step_pill_active(active_step_index: usize, pill_index: usize) -> bool {
    match pill_index {
        0 => active_step_index == 0 || active_step_index == 1,
        1 => active_step_index == 2,
        2 => active_step_index == 3,
        _ => false,
    }
}

pub fn resolve_selected_manifest_id(
    preferred: Option<&str>,
    manifests: &[&v1::ImportManifest],
) -> Option<String> {
    if let Some(id) = preferred
        && manifests
            .iter()
            .any(|m| m.r#ref.as_ref().is_some_and(|r| r.id == id))
    {
        return Some(id.to_owned());
    }
    manifests
        .first()
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| r.id.clone())
}

pub fn openable_mission_id(manifest: &v1::ImportManifest, item: &v1::ImportItem) -> Option<String> {
    let is_committed = manifest.status == Some(v1::ImportStatus::Committed as i32);
    if !is_committed || item.disposition != Some(v1::ImportItemDisposition::Imported as i32) {
        return None;
    }
    item.copy_ref
        .as_ref()
        .filter(|r| r.kind == "missions" && !r.id.is_empty())
        .map(|r| r.id.clone())
}

fn expand_leading_tilde(path: &str) -> Result<String, String> {
    let rest = if path == "~" {
        Some("")
    } else {
        path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
    };
    let Some(rest) = rest else {
        return Ok(path.to_owned());
    };
    let Some(home) = std::env::var_os("HOME") else {
        return Err("Cannot expand `~`: HOME environment variable is not set".to_owned());
    };
    let home = canonical_home_dir(Path::new(&home));
    let rest = rest.trim_start_matches(['/', '\\']);
    let expanded = if rest.is_empty() {
        home
    } else {
        home.join(rest)
    };
    Ok(expanded.to_string_lossy().into_owned())
}

pub fn build_import_source_ref(
    kind: ImportSourceKind,
    path: &str,
    environment_id: &str,
) -> Result<v1::Ref, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Source path is required".to_owned());
    }
    if trimmed.split(['/', '\\']).any(|segment| segment == "..") {
        return Err("Source path must not contain `..` traversal segments".to_owned());
    }
    let resolved = expand_leading_tilde(trimmed)?;
    Ok(v1::Ref {
        kind: kind.as_ref_kind().to_owned(),
        id: resolved,
        revision: 0,
        environment_id: environment_id.to_owned(),
    })
}

pub fn import_status_presentation(status: Option<i32>) -> (&'static str, Token, Token) {
    match status.and_then(|raw| v1::ImportStatus::try_from(raw).ok()) {
        Some(v1::ImportStatus::Previewed) => ("Previewed", theme::STATUS_BLUE, theme::ACCENT),
        Some(v1::ImportStatus::Staged) => {
            ("Staged", theme::STATUS_WARN, AgentState::NeedsYou.color())
        }
        Some(v1::ImportStatus::Committed) => (
            "Committed",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        Some(v1::ImportStatus::Cancelled) => ("Cancelled", theme::RAISED, theme::MUTED),
        Some(v1::ImportStatus::Removed) => {
            ("Removed", theme::STATUS_RED, AgentState::Failed.color())
        }
        None => ("Unknown", theme::RAISED, theme::MUTED),
    }
}

pub fn import_item_disposition_label(disposition: Option<i32>) -> (&'static str, Token, Token) {
    match disposition.and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok()) {
        Some(v1::ImportItemDisposition::New) => ("New", theme::STATUS_BLUE, theme::ACCENT),
        Some(v1::ImportItemDisposition::Duplicate) => (
            "Duplicate",
            theme::STATUS_WARN,
            AgentState::NeedsYou.color(),
        ),
        Some(v1::ImportItemDisposition::Skipped) => ("Skipped", theme::RAISED, theme::MUTED),
        Some(v1::ImportItemDisposition::Imported) => (
            "Imported",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        None => ("Pending", theme::RAISED, theme::MUTED),
    }
}

fn item_id(item: &v1::ImportItem) -> &str {
    item.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("")
}

fn is_item_selectable(item: &v1::ImportItem) -> bool {
    let skipped = item.disposition == Some(v1::ImportItemDisposition::Skipped as i32);
    !skipped && parse_skipped_cap_summary(&item.source_path).is_none() && !item_id(item).is_empty()
}

/// Computes explicit `selected_item_ids` for `stage_import_selected`: `Ok(vec![])` when all eligible are checked.
pub fn compute_selected_item_ids(
    items: &[&v1::ImportItem],
    deselected: Option<&HashSet<String>>,
) -> Result<Vec<String>, &'static str> {
    let eligible: Vec<&str> = items
        .iter()
        .copied()
        .filter(|item| is_item_selectable(item))
        .map(item_id)
        .collect();
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    let Some(deselected) = deselected.filter(|set| !set.is_empty()) else {
        return Ok(Vec::new());
    };
    let selected: Vec<String> = eligible
        .iter()
        .filter(|id| !deselected.contains(**id))
        .map(|id| (*id).to_owned())
        .collect();
    if selected.is_empty() {
        return Err("Select at least one item to stage.");
    }
    if selected.len() == eligible.len() {
        Ok(Vec::new())
    } else {
        Ok(selected)
    }
}

struct ImportWizardUiState {
    source_kind: ImportSourceKind,
    duplicate_policy: v1::DuplicatePolicy,
    selected_manifest_id: Option<String>,
    deselected_items: HashMap<String, HashSet<String>>,
    detected_sources: Option<Vec<DetectedImportSource>>,
}

impl Default for ImportWizardUiState {
    fn default() -> Self {
        Self {
            source_kind: ImportSourceKind::Repo,
            duplicate_policy: v1::DuplicatePolicy::Skip,
            selected_manifest_id: None,
            deselected_items: HashMap::new(),
            detected_sources: None,
        }
    }
}

fn ui_state() -> &'static Mutex<ImportWizardUiState> {
    static STATE: OnceLock<Mutex<ImportWizardUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ImportWizardUiState::default()))
}

fn cached_detected_sources() -> Vec<DetectedImportSource> {
    if let Some(cached) = ui_state().lock().detected_sources.clone() {
        return cached;
    }
    let detected = detect_local_sources();
    ui_state().lock().detected_sources = Some(detected.clone());
    detected
}

pub fn reset_import_wizard_ui_state() {
    *ui_state().lock() = ImportWizardUiState::default();
    subscribed_inputs().lock().clear();
    initial_refreshed_sessions().lock().clear();
}

fn subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn initial_refreshed_sessions() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn source_input(
    source_kind: ImportSourceKind,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let input = input_for(
        SOURCE_INPUT_KEY,
        TextInputConfig::single_line(source_kind.placeholder()),
        cx,
    );
    let id = input.entity_id();
    if subscribed_inputs().lock().insert(id) {
        cx.subscribe(&input, |_session, _entity, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn maybe_prefill_detected_path(
    input: &Entity<TextInput>,
    kind: ImportSourceKind,
    detected: &[DetectedImportSource],
    cx: &mut Context<DesktopSession>,
) {
    let Some(target) = detected.iter().find(|d| d.kind == kind) else {
        return;
    };
    let current = input.read(cx).text().trim().to_owned();
    let is_empty_or_detected = current.is_empty()
        || detected
            .iter()
            .any(|d| d.full_path == current || d.display_path == current);
    if is_empty_or_detected {
        let next = target.full_path.clone();
        input.update(cx, |ti, cx| ti.set_text(next, cx));
    }
}

fn badge_chip(label: impl Into<SharedString>, bg: Token, fg: Token, bump: f32) -> Div {
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(bg)
        .font_family(theme::FONT_MONO)
        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
        .text_color(fg)
        .child(label.into())
}

fn policy_label(policy: v1::DuplicatePolicy) -> &'static str {
    match policy {
        v1::DuplicatePolicy::Skip => "Skip existing",
        v1::DuplicatePolicy::Replace => "Replace",
        v1::DuplicatePolicy::KeepBoth => "Keep both",
    }
}

fn notice_banner(text: impl Into<SharedString>, warn: bool, bump: f32) -> Div {
    let (bg, fg, icon) = if warn {
        (theme::STATUS_WARN, AgentState::NeedsYou.color(), "triangle")
    } else {
        (theme::STATUS_BLUE, theme::ACCENT, "info")
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .min_w_0()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(
            div()
                .flex_shrink_0()
                .child(components::icon(icon, 12.0, fg)),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, fg, text.into())
                .flex_1()
                .min_w_0(),
        )
}

fn action_banner(text: String, ok: bool, bump: f32) -> Div {
    let (bg, fg, icon) = if ok {
        (
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
            "circle-check",
        )
    } else {
        (theme::STATUS_RED, AgentState::Failed.color(), "circle-x")
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(
            div()
                .flex_shrink_0()
                .child(components::icon(icon, 12.0, fg)),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, fg, text)
                .flex_1()
                .min_w_0(),
        )
}

fn checkbox_box(checked: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .w(px(15.0))
        .h(px(15.0))
        .rounded(px(4.0))
        .bg(if checked { theme::PRIMARY } else { theme::BG })
        .border_1()
        .border_color(if checked {
            theme::PRIMARY
        } else {
            theme::INPUT_EDGE
        })
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .text_color(theme::BG)
        .when(checked, |box_el| box_el.child("✓"))
}

/// Fills the panel with the live import pipeline: preview -> stage -> commit plus cancel/remove reverse states.
pub fn render_import_wizard(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let manifests = session.import_manifests();
    if manifests.is_empty() && initial_refreshed_sessions().lock().insert(cx.entity_id()) {
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |s, cx| s.refresh_imports(cx));
        });
    }
    let detected_sources = cached_detected_sources();
    let manifest_count = manifests.len();
    let item_count = session.snapshot.import_items.len();
    let (source_kind, duplicate_policy, selected_id) = {
        let st = ui_state().lock();
        (
            st.source_kind,
            st.duplicate_policy,
            st.selected_manifest_id.clone(),
        )
    };
    let input = source_input(source_kind, cx);
    let selected_id = resolve_selected_manifest_id(selected_id.as_deref(), &manifests);
    let selected_manifest = selected_id
        .as_deref()
        .and_then(|id| session.import_manifest(id));
    let active_step_index = selected_manifest
        .map(|manifest| {
            let manifest_id = manifest
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .unwrap_or_default();
            let items = session.import_items(manifest_id);
            available_import_actions(manifest, &items).stage_step_index + 1
        })
        .unwrap_or(0);
    let selected_status = selected_manifest
        .and_then(|manifest| manifest.status)
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok());
    let cancel_active = selected_status == Some(v1::ImportStatus::Cancelled);
    let remove_active = selected_status == Some(v1::ImportStatus::Removed);

    let toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .min_w_0()
        .h(px(layout::PANEL_TOOLBAR_H))
        .px(px(12.0))
        .gap(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_1()
                .min_w_0()
                .gap(px(8.0))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Import")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    format!("{manifest_count} manifests · {item_count} items"),
                )),
        )
        .child(
            components::secondary_button("import-wizard-refresh", "Refresh")
                .flex_shrink_0()
                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                    ui_state().lock().detected_sources = None;
                    session.refresh_imports(cx);
                    cx.notify();
                })),
        );

    let step_chips = ["1. Preview", "2. Stage", "3. Commit"]
        .into_iter()
        .enumerate()
        .map(|(idx, label)| (label, step_pill_active(active_step_index, idx)));
    let steps = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .min_w_0()
        .gap(px(6.0))
        .children(step_chips.map(|(label, active)| components::pill_chip(label, active)))
        .child(badge_chip(
            "Reverse: Cancel",
            if cancel_active {
                theme::STATUS_WARN
            } else {
                theme::RAISED
            },
            if cancel_active {
                AgentState::NeedsYou.color()
            } else {
                theme::MUTED
            },
            bump,
        ))
        .child(badge_chip(
            "Reverse: Remove",
            if remove_active {
                theme::STATUS_RED
            } else {
                theme::RAISED
            },
            if remove_active {
                AgentState::Failed.color()
            } else {
                theme::MUTED
            },
            bump,
        ));

    let detected_bar = (!detected_sources.is_empty()).then(|| {
        let mut cards = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .min_w_0()
            .gap(px(6.0));
        for detected in &detected_sources {
            let kind = detected.kind;
            let full_path = detected.full_path.clone();
            let active = source_kind == kind;
            let card_input = input.clone();
            cards = cards.child(
                div()
                    .id(SharedString::from(format!(
                        "import-detected-{}",
                        kind.as_ref_kind()
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(if active { theme::RAISED } else { theme::BG })
                    .border_1()
                    .border_color(if active {
                        theme::PRIMARY
                    } else {
                        theme::CARD_EDGE
                    })
                    .cursor_pointer()
                    .child(
                        components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::INK,
                            kind.label(),
                        )
                        .font_weight(FontWeight::MEDIUM),
                    )
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::ACCENT,
                        detected.display_path.clone(),
                    ))
                    .child(badge_chip(
                        "Live read-only",
                        theme::STATUS_POSITIVE,
                        AgentState::Running.color(),
                        bump,
                    ))
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().source_kind = kind;
                        let path = full_path.clone();
                        card_input.update(cx, |ti, cx| ti.set_text(path, cx));
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(4.0))
            .child(components::section_label("DETECTED ON THIS MACHINE"))
            .child(cards)
    });

    let detected_for_tabs = detected_sources.clone();
    let kind_chips = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .min_w_0()
        .gap(px(6.0))
        .children(ImportSourceKind::ALL.into_iter().map(|kind| {
            let detected_list = detected_for_tabs.clone();
            components::pill_chip(kind.label(), source_kind == kind)
                .id(SharedString::from(format!(
                    "import-kind-{}",
                    kind.as_ref_kind()
                )))
                .cursor_pointer()
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().source_kind = kind;
                    let ti = source_input(kind, cx);
                    if kind.is_snapshot() {
                        maybe_prefill_detected_path(&ti, kind, &detected_list, cx);
                    }
                    cx.notify();
                }))
        }));

    let selected_items = selected_manifest
        .and_then(|manifest| manifest.r#ref.as_ref())
        .map(|r| session.import_items(&r.id))
        .unwrap_or_default();
    let show_info_notice =
        should_show_disabled_mcp_notice(source_kind, selected_manifest, &selected_items);

    let preview_form = div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(components::section_label("PREVIEW SOURCE"))
        .children(detected_bar)
        .child(kind_chips)
        .when(show_info_notice, |form| {
            form.child(notice_banner(DISABLED_MCP_INERT_COPY_NOTICE, false, bump))
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme::BG)
                        .border_1()
                        .border_color(theme::INPUT_EDGE)
                        .child(input.clone()),
                )
                .child(
                    components::primary_button("import-wizard-preview", "Preview import")
                        .flex_shrink_0()
                        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                            let kind = ui_state().lock().source_kind;
                            let raw = source_input(kind, cx).read(cx).text().to_owned();
                            let env_id = session.snapshot.environment_id.clone();
                            match build_import_source_ref(kind, &raw, &env_id) {
                                Ok(source_ref) => {
                                    session.last_error = None;
                                    session.preview_import(source_ref, cx);
                                }
                                Err(message) => {
                                    session.last_error = Some(message);
                                    cx.notify();
                                }
                            }
                        })),
                ),
        )
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                format!(
                    "{} Nothing is committed until you stage and commit it.",
                    source_kind.helper_copy()
                ),
            )
            .min_w_0(),
        );

    let mut manifest_rows = div().flex().flex_col().min_w_0().gap(px(6.0));
    if manifests.is_empty() {
        manifest_rows = manifest_rows.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "No import manifests yet. Pick a detected local source above or enter a path to preview.",
            )
            .min_w_0(),
        );
    }
    for manifest in manifests {
        let Some(manifest_ref) = manifest.r#ref.clone() else {
            continue;
        };
        let id = manifest_ref.id.clone();
        let status = manifest.status;
        let (status_label, status_bg, status_fg) = import_status_presentation(status);
        let source_path = manifest
            .source_ref
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        let row_kind_label = manifest.source_ref.as_ref().map_or_else(String::new, |r| {
            ImportSourceKind::from_ref_kind(&r.kind)
                .map_or_else(|| r.kind.clone(), |k| k.label().to_owned())
        });
        let active = selected_id.as_deref() == Some(id.as_str());
        let row = div()
            .id(SharedString::from(format!("import-manifest-{id}")))
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(4.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(if active { theme::RAISED } else { theme::PANEL })
            .border_1()
            .border_color(if active {
                theme::PRIMARY
            } else {
                theme::CARD_EDGE
            })
            .cursor_pointer()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .min_w_0()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .gap(px(6.0))
                            .child(badge_chip(status_label, status_bg, status_fg, bump))
                            .child(badge_chip(
                                row_kind_label,
                                theme::RAISED,
                                theme::MUTED,
                                bump,
                            ))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::INK,
                                id.clone(),
                            ))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::TERTIARY,
                                format!("rev {}", manifest_ref.revision),
                            )),
                    )
                    .child(
                        components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            format!(
                                "{} items · {} duplicates",
                                manifest.item_count, manifest.duplicate_count
                            ),
                        )
                        .flex_shrink_0(),
                    ),
            )
            .child(
                components::mono(theme::size::MONO_COUNTER + bump, theme::ACCENT, source_path)
                    .min_w_0()
                    .overflow_hidden(),
            )
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                {
                    let mut st = ui_state().lock();
                    st.selected_manifest_id = Some(id.clone());
                    st.duplicate_policy = v1::DuplicatePolicy::Skip;
                }
                if session.import_items(&id).is_empty() {
                    session.refresh_import_items(manifest_ref.clone(), cx);
                }
                cx.notify();
            }));
        manifest_rows = manifest_rows.child(row);
    }

    let detail: AnyElement = match selected_manifest {
        None => div()
            .p(px(12.0))
            .min_w_0()
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "Select a manifest to inspect its items and available actions.",
            ))
            .into_any_element(),
        Some(manifest) => {
            let manifest_id = manifest
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_default();
            let manifest_ref = manifest.r#ref.clone().unwrap_or_default();
            let items = session.import_items(&manifest_id);
            let actions = available_import_actions(manifest, &items);
            let (status_label, status_bg, status_fg) = import_status_presentation(manifest.status);
            let terminal = matches!(
                manifest
                    .status
                    .and_then(|raw| v1::ImportStatus::try_from(raw).ok()),
                Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed)
            );
            let source_ref = manifest.source_ref.clone().unwrap_or_default();
            let source_kind = ImportSourceKind::from_ref_kind(&source_ref.kind);
            let counts = summarize_import_preview(manifest, &items);
            let deselected_for_manifest: HashSet<String> = ui_state()
                .lock()
                .deselected_items
                .get(&manifest_id)
                .cloned()
                .unwrap_or_default();

            let first_committed_mission: Option<String> = items
                .iter()
                .find_map(|item| openable_mission_id(manifest, item));
            let committed_thread_count = items
                .iter()
                .filter(|item| openable_mission_id(manifest, item).is_some())
                .count();

            let policy_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .min_w_0()
                .gap(px(6.0))
                .child(components::section_label("DUPLICATE POLICY"))
                .children(
                    [v1::DuplicatePolicy::Skip, v1::DuplicatePolicy::KeepBoth]
                        .into_iter()
                        .map(|policy| {
                            components::pill_chip(policy_label(policy), duplicate_policy == policy)
                                .id(SharedString::from(format!(
                                    "import-policy-{}",
                                    policy as i32
                                )))
                                .cursor_pointer()
                                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().duplicate_policy = policy;
                                    cx.notify();
                                }))
                        }),
                );

            let mut items_col = div().flex().flex_col().min_w_0().gap(px(8.0));
            if items.is_empty() {
                items_col = items_col.child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        "Items not hydrated yet — select the manifest to load them.",
                    )
                    .min_w_0(),
                );
            } else {
                for group in ImportItemGroup::ORDER {
                    let group_items: Vec<&v1::ImportItem> = items
                        .iter()
                        .copied()
                        .filter(|item| classify_import_item_group(item) == group)
                        .collect();
                    if group_items.is_empty() {
                        continue;
                    }
                    let selectable_ids: Vec<String> = group_items
                        .iter()
                        .copied()
                        .filter(|item| is_item_selectable(item))
                        .map(|item| item_id(item).to_owned())
                        .collect();
                    let selected_in_group = selectable_ids
                        .iter()
                        .filter(|id| !deselected_for_manifest.contains(*id))
                        .count();

                    let mut header = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .min_w_0()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .min_w_0()
                                .gap(px(6.0))
                                .child(components::section_label(group.label().to_uppercase()))
                                .child(badge_chip(
                                    if actions.can_stage && !selectable_ids.is_empty() {
                                        format!("{selected_in_group}/{}", group_items.len())
                                    } else {
                                        format!("{}", group_items.len())
                                    },
                                    theme::PANEL,
                                    theme::MUTED,
                                    bump,
                                )),
                        );

                    if actions.can_stage && !selectable_ids.is_empty() {
                        let all_manifest_id = manifest_id.clone();
                        let all_ids = selectable_ids.clone();
                        let none_manifest_id = manifest_id.clone();
                        let none_ids = selectable_ids.clone();
                        header = header.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_shrink_0()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "import-group-all-{}",
                                            group.slug()
                                        )))
                                        .cursor_pointer()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(theme::PANEL)
                                        .child(components::text(
                                            theme::size::CHROME_SMALL + bump,
                                            theme::ACCENT,
                                            "Select all",
                                        ))
                                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                                            let mut st = ui_state().lock();
                                            if let Some(set) =
                                                st.deselected_items.get_mut(&all_manifest_id)
                                            {
                                                for id in &all_ids {
                                                    set.remove(id);
                                                }
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "import-group-none-{}",
                                            group.slug()
                                        )))
                                        .cursor_pointer()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(theme::PANEL)
                                        .child(components::text(
                                            theme::size::CHROME_SMALL + bump,
                                            theme::MUTED,
                                            "None",
                                        ))
                                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                                            let mut st = ui_state().lock();
                                            let set = st
                                                .deselected_items
                                                .entry(none_manifest_id.clone())
                                                .or_default();
                                            for id in &none_ids {
                                                set.insert(id.clone());
                                            }
                                            cx.notify();
                                        })),
                                ),
                        );
                    }

                    let mut group_rows = div().flex().flex_col().min_w_0().gap(px(4.0));
                    for (idx, item) in group_items.iter().enumerate() {
                        let (disposition_label, disposition_bg, disposition_fg) =
                            import_item_disposition_label(item.disposition);
                        let is_skipped =
                            item.disposition == Some(v1::ImportItemDisposition::Skipped as i32);
                        let skip_reason = if is_skipped {
                            item_skip_reason_label(&item.source_path)
                        } else {
                            None
                        };
                        let cap_row =
                            is_skipped && parse_skipped_cap_summary(&item.source_path).is_some();
                        let selectable = actions.can_stage && is_item_selectable(item);
                        let id_str = item_id(item).to_owned();
                        let is_checked = selectable && !deselected_for_manifest.contains(&id_str);

                        let primary_title = item
                            .title
                            .as_deref()
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or(&item.source_path)
                            .to_owned();
                        let secondary_detail: Option<String> = match (
                            item.detail.as_deref().filter(|d| !d.trim().is_empty()),
                            item.message_count,
                        ) {
                            (Some(d), Some(n)) if !d.contains("message") => {
                                Some(format!("{d} · {n} messages"))
                            }
                            (Some(d), _) => Some(d.to_owned()),
                            (None, Some(n)) => Some(format!("{n} messages")),
                            (None, None)
                                if item.title.as_deref().is_some_and(|t| !t.is_empty()) =>
                            {
                                Some(item.source_path.clone())
                            }
                            (None, None) => None,
                        };

                        let open_mission_id = openable_mission_id(manifest, item);

                        let mut badges = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_shrink_0()
                            .gap(px(4.0));
                        if is_mcp_definition_item(item) {
                            badges = badges.child(badge_chip(
                                "MCP",
                                theme::STATUS_BLUE,
                                theme::ACCENT,
                                bump,
                            ));
                        }
                        if let Some(reason) = skip_reason {
                            badges = badges.child(badge_chip(
                                reason,
                                theme::STATUS_WARN,
                                AgentState::NeedsYou.color(),
                                bump,
                            ));
                        }
                        badges = badges.child(badge_chip(
                            disposition_label,
                            disposition_bg,
                            disposition_fg,
                            bump,
                        ));
                        if let Some(mission_id) = open_mission_id {
                            let btn_id = format!("import-open-thread-{mission_id}");
                            badges = badges.child(
                                components::secondary_button(
                                    SharedString::from(btn_id),
                                    "Open thread",
                                )
                                .flex_shrink_0()
                                .on_click(cx.listener(
                                    move |session, _: &ClickEvent, _, cx| {
                                        session.select_mission(mission_id.clone(), cx);
                                    },
                                )),
                            );
                        }

                        let label_col = div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.0))
                            .child(
                                components::text(
                                    theme::size::CHROME_SMALL + bump,
                                    if selectable && !is_checked {
                                        theme::MUTED
                                    } else {
                                        theme::INK
                                    },
                                    primary_title,
                                )
                                .font_weight(FontWeight::MEDIUM)
                                .min_w_0()
                                .overflow_hidden(),
                            )
                            .when_some(secondary_detail, |col, detail_text| {
                                col.child(
                                    components::mono(
                                        theme::size::MONO_COUNTER + bump,
                                        theme::TERTIARY,
                                        detail_text,
                                    )
                                    .min_w_0()
                                    .overflow_hidden(),
                                )
                            });

                        let mut row = div()
                            .id(SharedString::from(format!(
                                "import-item-{}-{idx}",
                                group.slug()
                            )))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .min_w_0()
                            .gap(px(8.0))
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(6.0))
                            .bg(theme::PANEL)
                            .border_1()
                            .border_color(if cap_row {
                                AgentState::NeedsYou.color()
                            } else {
                                theme::CARD_EDGE
                            });

                        if selectable {
                            let toggle_manifest_id = manifest_id.clone();
                            let toggle_item_id = id_str.clone();
                            row = row
                                .cursor_pointer()
                                .child(checkbox_box(is_checked))
                                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                                    let mut st = ui_state().lock();
                                    let set = st
                                        .deselected_items
                                        .entry(toggle_manifest_id.clone())
                                        .or_default();
                                    if !set.remove(&toggle_item_id) {
                                        set.insert(toggle_item_id.clone());
                                    }
                                    cx.notify();
                                }));
                        }

                        row = row.child(label_col).child(badges);
                        group_rows = group_rows.child(row);
                    }

                    items_col = items_col.child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap(px(4.0))
                            .child(header)
                            .child(group_rows),
                    );
                }
            }

            let mut count_chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .min_w_0()
                .gap(px(6.0))
                .child(badge_chip(
                    format!("{} new", counts.new),
                    theme::STATUS_BLUE,
                    theme::ACCENT,
                    bump,
                ))
                .child(badge_chip(
                    format!("{} duplicate", counts.duplicate),
                    theme::STATUS_WARN,
                    AgentState::NeedsYou.color(),
                    bump,
                ))
                .child(badge_chip(
                    format!("{} skipped", counts.skipped),
                    theme::RAISED,
                    theme::MUTED,
                    bump,
                ));
            if counts.imported > 0 {
                count_chips = count_chips.child(badge_chip(
                    format!("{} imported", counts.imported),
                    theme::STATUS_POSITIVE,
                    AgentState::Running.color(),
                    bump,
                ));
            }
            if counts.mcp_definitions > 0 {
                count_chips = count_chips.child(badge_chip(
                    format!("{} MCP", counts.mcp_definitions),
                    theme::STATUS_BLUE,
                    theme::ACCENT,
                    bump,
                ));
            }
            if counts.over_limit_skipped > 0 {
                count_chips = count_chips.child(badge_chip(
                    format!("+{} over 500-item cap", counts.over_limit_skipped),
                    theme::STATUS_WARN,
                    AgentState::NeedsYou.color(),
                    bump,
                ));
            }
            let cap_banner = (!counts.cap_summaries.is_empty()).then(|| {
                notice_banner(
                    format!(
                        "Preview truncated: {}.",
                        counts
                            .cap_summaries
                            .iter()
                            .map(|c| c.label.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                    true,
                    bump,
                )
            });

            let committed_banner = first_committed_mission.map(|first_id| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .min_w_0()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::STATUS_POSITIVE)
                    .border_1()
                    .border_color(AgentState::Running.color())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .gap(px(6.0))
                            .child(div().flex_shrink_0().child(components::icon(
                                "circle-check",
                                12.0,
                                AgentState::Running.color(),
                            )))
                            .child(
                                components::text(
                                    theme::size::CHROME_SMALL + bump,
                                    AgentState::Running.color(),
                                    format!(
                                        "Committed {committed_thread_count} live thread{} ready to continue in Akort.",
                                        if committed_thread_count == 1 { "" } else { "s" }
                                    ),
                                )
                                .flex_1()
                                .min_w_0(),
                            ),
                    )
                    .child(
                        components::primary_button(
                            "import-wizard-open-first-thread",
                            "Open first thread",
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.select_mission(first_id.clone(), cx);
                            },
                        )),
                    )
            });

            let mut actions_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .min_w_0()
                .gap(px(8.0));
            let mut has_actions = false;
            if actions.can_stage {
                has_actions = true;
                let stage_ref = manifest_ref.clone();
                let stage_manifest_id = manifest_id.clone();
                let cancel_ref = manifest_ref.clone();
                actions_row = actions_row
                    .child(
                        components::primary_button("import-wizard-stage", "Stage import")
                            .flex_shrink_0()
                            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                let (policy, deselected) = {
                                    let st = ui_state().lock();
                                    (
                                        st.duplicate_policy,
                                        st.deselected_items.get(&stage_manifest_id).cloned(),
                                    )
                                };
                                let current_items = session.import_items(&stage_manifest_id);
                                match compute_selected_item_ids(&current_items, deselected.as_ref())
                                {
                                    Ok(selected_ids) => {
                                        session.last_error = None;
                                        session.stage_import_selected(
                                            stage_ref.clone(),
                                            policy,
                                            selected_ids,
                                            cx,
                                        );
                                    }
                                    Err(message) => {
                                        session.last_error = Some(message.to_owned());
                                        cx.notify();
                                    }
                                }
                            })),
                    )
                    .child(
                        components::danger_button(
                            "import-wizard-cancel-previewed",
                            "Cancel import",
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.cancel_import(cancel_ref.clone(), cx);
                            },
                        )),
                    );
            }
            if actions.can_commit {
                has_actions = true;
                let commit_ref = manifest_ref.clone();
                let cancel_ref = manifest_ref.clone();
                actions_row = actions_row
                    .child(
                        components::primary_button("import-wizard-commit", "Commit import")
                            .flex_shrink_0()
                            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                session.commit_import(commit_ref.clone(), cx);
                            })),
                    )
                    .child(
                        components::danger_button(
                            "import-wizard-cancel-staged",
                            "Cancel staged import",
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.cancel_import(cancel_ref.clone(), cx);
                            },
                        )),
                    );
            }
            if actions.can_remove {
                has_actions = true;
                let revision = manifest_ref.revision;
                if let Some(target_ref) = actions.remove_ref.clone() {
                    let label = if actions.removable_copies.len() > 1 {
                        "Remove imported items".to_owned()
                    } else if let Some(copy) = actions.removable_copies.first() {
                        format!("Remove imported {}", copy.kind)
                    } else {
                        "Remove import".to_owned()
                    };
                    actions_row = actions_row.child(
                        components::danger_button(
                            SharedString::from(format!("import-wizard-remove-{}", target_ref.id)),
                            label,
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.remove_import(target_ref.clone(), revision, cx);
                            },
                        )),
                    );
                }
            }

            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .min_w_0()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_1()
                                .min_w_0()
                                .gap(px(6.0))
                                .child(badge_chip(status_label, status_bg, status_fg, bump))
                                .child(
                                    components::mono(
                                        theme::size::MONO_COUNTER + bump,
                                        theme::ACCENT,
                                        source_ref.id.clone(),
                                    )
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden(),
                                ),
                        )
                        .child(
                            components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::MUTED,
                                source_kind
                                    .map_or(source_ref.kind.clone(), |k| k.label().to_owned()),
                            )
                            .flex_shrink_0(),
                        ),
                )
                .children(committed_banner)
                .when(actions.can_stage, |detail| detail.child(policy_row))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(px(4.0))
                        .child(components::section_label(
                            if !counts.hydrated && counts.total > 0 {
                                format!("ITEMS (0 / {})", counts.total)
                            } else {
                                format!("ITEMS ({})", items.len())
                            },
                        ))
                        .child(count_chips)
                        .children(cap_banner)
                        .child(items_col),
                )
                .when(terminal, |detail| {
                    let status_word = if manifest.status
                        == Some(v1::ImportStatus::Removed as i32)
                    {
                        "removed"
                    } else {
                        "cancelled"
                    };
                    detail
                        .child(action_banner(
                            format!(
                                "Import {status_word}. Nothing else is pending for this manifest — re-preview the source to start over."
                            ),
                            true,
                            bump,
                        ))
                        .child(
                            div().flex().flex_row().child(
                                components::secondary_button(
                                    "import-wizard-repreview",
                                    "Re-preview source",
                                )
                                .flex_shrink_0()
                                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                    let kind = ImportSourceKind::from_ref_kind(&source_ref.kind)
                                        .unwrap_or(ImportSourceKind::Repo);
                                    let env_id = session.snapshot.environment_id.clone();
                                    if let Ok(next_ref) =
                                        build_import_source_ref(kind, &source_ref.id, &env_id)
                                    {
                                        session.preview_import(next_ref, cx);
                                    }
                                })),
                            ),
                        )
                })
                .when(has_actions, |detail| detail.child(actions_row))
                .into_any_element()
        }
    };

    let error_banner: AnyElement = match session.last_error.as_ref() {
        Some(message) => action_banner(message.clone(), false, bump).into_any_element(),
        None => div().into_any_element(),
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .min_w_0()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(
            div()
                .id("import-wizard-scroll")
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(10.0))
                .p(px(12.0))
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .child(steps)
                .child(error_banner)
                .child(preview_form)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(px(6.0))
                        .child(components::section_label(format!(
                            "MANIFESTS ({manifest_count})"
                        )))
                        .child(manifest_rows),
                )
                .child(components::section_label("DETAIL"))
                .child(detail),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_item(
        id: &str,
        kind: Option<&str>,
        disposition: v1::ImportItemDisposition,
    ) -> v1::ImportItem {
        v1::ImportItem {
            r#ref: Some(v1::Ref {
                kind: "import_items".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            }),
            manifest_id: "import-1".to_owned(),
            source_path: format!("/src/{id}"),
            disposition: Some(disposition as i32),
            item_kind: kind.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn classify_groups_and_selected_item_ids_behave_consistently() {
        let proj = make_item("i-1", Some("project"), v1::ImportItemDisposition::New);
        let thread = make_item("i-2", Some("thread"), v1::ImportItemDisposition::New);
        let mcp = make_item("i-3", Some("mcp_server"), v1::ImportItemDisposition::New);
        let skipped = make_item("i-4", Some("thread"), v1::ImportItemDisposition::Skipped);

        assert_eq!(classify_import_item_group(&proj), ImportItemGroup::Projects);
        assert_eq!(
            classify_import_item_group(&thread),
            ImportItemGroup::Threads
        );
        assert_eq!(
            classify_import_item_group(&mcp),
            ImportItemGroup::McpServers
        );
        assert!(is_mcp_definition_item(&mcp));

        let all = [&proj, &thread, &mcp, &skipped];
        assert_eq!(
            compute_selected_item_ids(&all, None).unwrap(),
            Vec::<String>::new()
        );

        let mut deselected = HashSet::new();
        deselected.insert("i-2".to_owned());
        assert_eq!(
            compute_selected_item_ids(&all, Some(&deselected)).unwrap(),
            vec!["i-1".to_owned(), "i-3".to_owned()]
        );

        deselected.insert("i-1".to_owned());
        deselected.insert("i-3".to_owned());
        assert!(compute_selected_item_ids(&all, Some(&deselected)).is_err());
    }

    #[test]
    fn removable_copy_accepts_all_migrated_entity_kinds() {
        for kind in ["projects", "missions", "threads", "mcp_servers", "imports"] {
            let r = v1::Ref {
                kind: kind.to_owned(),
                id: "x-1".to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            };
            assert!(removable_copy(&r), "expected {kind} to be removable");
        }
        let empty = v1::Ref {
            kind: "missions".to_owned(),
            id: String::new(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        };
        assert!(!removable_copy(&empty));
    }

    #[test]
    fn detect_local_sources_under_finds_present_installations() {
        let dir = std::env::temp_dir().join(format!("akort-detect-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".t3/userdata")).unwrap();
        std::fs::write(dir.join(".t3/userdata/statev2.sqlite"), b"").unwrap();
        std::fs::create_dir_all(dir.join(".claude")).unwrap();

        let detected = detect_local_sources_under(&dir);
        assert_eq!(detected.len(), 2);
        assert_eq!(detected[0].kind, ImportSourceKind::T3Code);
        assert_eq!(detected[0].display_path, "~/.t3/userdata");
        assert_eq!(detected[1].kind, ImportSourceKind::ClaudeCode);
        assert_eq!(detected[1].display_path, "~/.claude");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
