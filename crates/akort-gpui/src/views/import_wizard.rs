//! Import wizard: preview, stage and commit import manifests and their items.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;
use std::collections::HashSet;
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
            Self::T3Code => "/path/to/statev2-snapshot.sqlite",
            Self::ClaudeCode => "/path/to/claude-snapshot",
            Self::Codex => "/path/to/codex-snapshot",
        }
    }

    pub fn snapshot_warning(self) -> Option<&'static str> {
        match self {
            Self::Repo | Self::Session => None,
            Self::T3Code => Some(
                "Point at a stopped, quiesced copy of statev2.sqlite with no active -wal, -shm or -journal sidecars. Never point at the live database (~/.t3/userdata/statev2.sqlite).",
            ),
            Self::ClaudeCode => Some(
                "Point at a stopped, quiesced copy of the Claude Code snapshot directory. Never point at the live ~/.claude directory.",
            ),
            Self::Codex => Some(
                "Point at a stopped, quiesced copy of the Codex CLI snapshot directory. Never point at the live ~/.codex directory.",
            ),
        }
    }

    pub fn helper_copy(self) -> &'static str {
        match self {
            Self::Repo => {
                "Previews a local repository as a new project. Nothing is copied until you commit."
            }
            Self::Session => {
                "Previews one session transcript (.jsonl) as an inert imported thread."
            }
            Self::T3Code => {
                "Previews threads from a T3 Code / Umcode state snapshot as inert imported threads."
            }
            Self::ClaudeCode => {
                "Previews conversations from a Claude Code snapshot directory as inert imported threads."
            }
            Self::Codex => {
                "Previews sessions from a Codex CLI snapshot directory as inert imported threads."
            }
        }
    }
}

pub const DISABLED_MCP_INERT_COPY_NOTICE: &str = "Imported transcripts are read-only inert history and are never added to the runnable ledger. MCP server definitions stay disabled. Secrets, credentials and live sessions are excluded.";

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
    item.source_path.contains(MCP_MARKER)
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
    pub stage_step_index: usize,
}

fn removable_copy(copy_ref: &v1::Ref) -> bool {
    matches!(copy_ref.kind.as_str(), "projects" | "threads") && !copy_ref.id.is_empty()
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
    Ok(v1::Ref {
        kind: kind.as_ref_kind().to_owned(),
        id: trimmed.to_owned(),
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

struct ImportWizardUiState {
    source_kind: ImportSourceKind,
    duplicate_policy: v1::DuplicatePolicy,
    selected_manifest_id: Option<String>,
}

impl Default for ImportWizardUiState {
    fn default() -> Self {
        Self {
            source_kind: ImportSourceKind::Repo,
            duplicate_policy: v1::DuplicatePolicy::Skip,
            selected_manifest_id: None,
        }
    }
}

fn ui_state() -> &'static Mutex<ImportWizardUiState> {
    static STATE: OnceLock<Mutex<ImportWizardUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ImportWizardUiState::default()))
}

pub fn reset_import_wizard_ui_state() {
    *ui_state().lock() = ImportWizardUiState::default();
    subscribed_inputs().lock().clear();
}

fn subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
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
        v1::DuplicatePolicy::Skip => "Skip",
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
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(components::icon(icon, 12.0, fg))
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
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(components::icon(icon, 12.0, fg))
        .child(components::text(theme::size::CHROME_SMALL + bump, fg, text))
}

/// Fills the panel with the live import pipeline: preview -> stage -> commit plus cancel/remove reverse states.
pub fn render_import_wizard(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let manifests = session.import_manifests();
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
            components::secondary_button("import-wizard-refresh", "Refresh").on_click(cx.listener(
                |session, _: &ClickEvent, _, cx| {
                    session.refresh_imports(cx);
                },
            )),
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

    let kind_chips = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .children(ImportSourceKind::ALL.into_iter().map(|kind| {
            components::pill_chip(kind.label(), source_kind == kind)
                .id(SharedString::from(format!(
                    "import-kind-{}",
                    kind.as_ref_kind()
                )))
                .cursor_pointer()
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().source_kind = kind;
                    source_input(kind, cx);
                    cx.notify();
                }))
        }));

    let selected_items = selected_manifest
        .and_then(|manifest| manifest.r#ref.as_ref())
        .map(|r| session.import_items(&r.id))
        .unwrap_or_default();
    let show_mcp_notice =
        should_show_disabled_mcp_notice(source_kind, selected_manifest, &selected_items);

    let preview_form = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(components::section_label("PREVIEW SOURCE"))
        .child(kind_chips)
        .when_some(source_kind.snapshot_warning(), |form, warning| {
            form.child(notice_banner(warning, true, bump))
        })
        .when(show_mcp_notice, |form| {
            form.child(notice_banner(DISABLED_MCP_INERT_COPY_NOTICE, false, bump))
        })
        .child(
            div()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::INPUT_EDGE)
                .child(input.clone()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    format!(
                        "{} Nothing is committed until you stage and commit it.",
                        source_kind.helper_copy()
                    ),
                ))
                .child(
                    components::primary_button("import-wizard-preview", "Preview import").on_click(
                        cx.listener(move |session, _: &ClickEvent, _, cx| {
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
                        }),
                    ),
                ),
        );

    let mut manifest_rows = div().flex().flex_col().gap(px(6.0));
    if manifests.is_empty() {
        manifest_rows = manifest_rows.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "No import manifests yet. Preview a local repository, a session transcript, or a T3 Code, Claude Code or Codex CLI snapshot to begin.",
        ));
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
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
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
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::MUTED,
                        format!(
                            "{} items · {} duplicates",
                            manifest.item_count, manifest.duplicate_count
                        ),
                    )),
            )
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::ACCENT,
                source_path,
            ))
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

            let policy_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::section_label("DUPLICATE POLICY"))
                .children(
                    [
                        v1::DuplicatePolicy::Skip,
                        v1::DuplicatePolicy::Replace,
                        v1::DuplicatePolicy::KeepBoth,
                    ]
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

            let mut items_col = div().flex().flex_col().gap(px(4.0));
            if items.is_empty() {
                items_col = items_col.child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Items not hydrated yet — select the manifest to load them.",
                ));
            }
            for item in &items {
                let (disposition_label, disposition_bg, disposition_fg) =
                    import_item_disposition_label(item.disposition);
                let copy_tag = item
                    .copy_ref
                    .as_ref()
                    .map(|r| format!(" → {}:{}", r.kind, r.id))
                    .unwrap_or_default();
                let is_skipped =
                    item.disposition == Some(v1::ImportItemDisposition::Skipped as i32);
                let skip_reason = if is_skipped {
                    item_skip_reason_label(&item.source_path)
                } else {
                    None
                };
                let cap_row = is_skipped && parse_skipped_cap_summary(&item.source_path).is_some();
                let mut badges = div().flex().flex_row().items_center().gap(px(4.0));
                if is_mcp_definition_item(item) {
                    badges = badges.child(badge_chip(
                        "MCP · disabled",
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
                items_col = items_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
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
                        })
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::INK,
                            format!("{}{}", item.source_path, copy_tag),
                        ))
                        .child(badges),
                );
            }

            let mut count_chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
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
                    format!("{} skipped/unsupported", counts.skipped),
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
                    format!("{} MCP (disabled)", counts.mcp_definitions),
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

            let mut actions_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0));
            let mut has_actions = false;
            if actions.can_stage {
                has_actions = true;
                let stage_ref = manifest_ref.clone();
                let cancel_ref = manifest_ref.clone();
                actions_row = actions_row
                    .child(
                        components::primary_button("import-wizard-stage", "Stage import").on_click(
                            cx.listener(move |session, _: &ClickEvent, _, cx| {
                                let policy = ui_state().lock().duplicate_policy;
                                session.stage_import(stage_ref.clone(), policy, cx);
                            }),
                        ),
                    )
                    .child(
                        components::danger_button(
                            "import-wizard-cancel-previewed",
                            "Cancel import",
                        )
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
                            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                session.commit_import(commit_ref.clone(), cx);
                            })),
                    )
                    .child(
                        components::danger_button(
                            "import-wizard-cancel-staged",
                            "Cancel staged import",
                        )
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
                for (idx, copy) in actions.removable_copies.iter().enumerate() {
                    let copy_ref = copy.clone();
                    let label = format!("Remove imported {}", copy_ref.kind);
                    actions_row = actions_row.child(
                        components::danger_button(
                            SharedString::from(format!(
                                "import-wizard-remove-{}-{idx}",
                                copy_ref.id
                            )),
                            label,
                        )
                        .on_click(cx.listener(
                            move |session, _: &ClickEvent, _, cx| {
                                session.remove_import(copy_ref.clone(), revision, cx);
                            },
                        )),
                    );
                }
            }

            div()
                .flex()
                .flex_col()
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
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(badge_chip(status_label, status_bg, status_fg, bump))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::ACCENT,
                                    source_ref.id.clone(),
                                )),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            source_kind.map_or(source_ref.kind.clone(), |k| k.label().to_owned()),
                        )),
                )
                .when(actions.can_stage, |detail| detail.child(policy_row))
                .child(
                    div()
                        .flex()
                        .flex_col()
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
                            components::secondary_button(
                                "import-wizard-repreview",
                                "Re-preview source",
                            )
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
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(
            div()
                .id("import-wizard-scroll")
                .flex()
                .flex_col()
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
