//! OLED Project Settings modal: icon/favicon editor, multirepo tracked folders, and archive toggle.

use std::collections::HashMap;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, Global, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Stateful, StatefulInteractiveElement, Styled,
    Subscription, div, px,
};

use crate::components;
use crate::layout::{LayoutRects, Rect};
use crate::project_icon::project_monogram;
use crate::project_palette::ProjectColor;
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme;
use crate::v1;
use crate::views::overlays::project_display_name;
use crate::views::placed;

pub mod folders;
pub mod icon_picker;

pub const PROJECT_SETTINGS_W: f32 = 680.0;
pub const PROJECT_SETTINGS_MAX_H: f32 = 580.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InputSlot {
    FaviconPath = 0,
    Emoji = 1,
    Monogram = 2,
    FolderName = 3,
    FolderPath = 4,
}

const INPUT_SLOTS: [InputSlot; 5] = [
    InputSlot::FaviconPath,
    InputSlot::Emoji,
    InputSlot::Monogram,
    InputSlot::FolderName,
    InputSlot::FolderPath,
];

const INPUT_SPECS: [(&str, &str, bool, f32, bool); 5] = [
    (
        "project-settings-favicon-path",
        "public/favicon.svg (blank = auto-detect)",
        true,
        theme::size::CHROME_SMALL,
        false,
    ),
    (
        "project-settings-emoji-input",
        "🚀",
        false,
        theme::size::CHROME,
        false,
    ),
    (
        "project-settings-monogram-input",
        "Up to 3 chars (e.g. AK)",
        false,
        theme::size::CHROME,
        false,
    ),
    (
        "project-settings-folder-name-input",
        "Display name (optional)",
        false,
        theme::size::CHROME_SMALL,
        true,
    ),
    (
        "project-settings-folder-path-input",
        "/absolute/path/to/repo",
        true,
        theme::size::CHROME_SMALL,
        true,
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectIconMode {
    #[default]
    AutoFavicon,
    Lucide,
    Emoji,
    Monogram,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ProjectSettingsBaseline {
    name: String,
    icon: Option<v1::ProjectIcon>,
    favicon_path: String,
    archived: bool,
    tracked_folders: Vec<v1::TrackedFolder>,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectSettingsDraft {
    pub project_id: String,
    pub base_revision: u64,
    pub last_seen_revision: u64,
    pub was_open: bool,
    pub name: String,
    pub mode: ProjectIconMode,
    pub color: ProjectColor,
    pub lucide_name: String,
    pub emoji: String,
    pub monogram: String,
    pub favicon_path: String,
    pub tracked_folders: Vec<v1::TrackedFolder>,
    pub new_folder_name: String,
    pub new_folder_path: String,
    pub archived: bool,
    pub name_dirty: bool,
    pub icon_dirty: bool,
    pub favicon_path_dirty: bool,
    pub archived_dirty: bool,
    pub folders_dirty: bool,
    pub saving: bool,
    pub stale_remote_notice: Option<String>,
    pub error: Option<String>,
    baseline: ProjectSettingsBaseline,
}

impl ProjectSettingsDraft {
    pub fn sync_dirty_flags(&mut self) {
        self.name_dirty = self.name.trim() != self.baseline.name.trim();
        self.icon_dirty = icon_picker::draft_icon(self, None) != self.baseline.icon;
        self.favicon_path_dirty = self.favicon_path.trim() != self.baseline.favicon_path.trim();
        self.archived_dirty = self.archived != self.baseline.archived;
        self.folders_dirty = self.tracked_folders != self.baseline.tracked_folders;
    }

    pub fn is_dirty(&self) -> bool {
        self.name_dirty
            || self.icon_dirty
            || self.favicon_path_dirty
            || self.archived_dirty
            || self.folders_dirty
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectSettingsPatch {
    pub name: Option<String>,
    pub archived: Option<bool>,
    pub set_icon: bool,
    pub icon: Option<v1::ProjectIcon>,
    pub favicon_path: Option<String>,
    pub set_tracked_folders: bool,
    pub tracked_folders: Vec<v1::TrackedFolder>,
}

#[derive(Default)]
struct SessionState {
    draft: ProjectSettingsDraft,
    session_seq: u64,
    modal_instance_id: u64,
    pending_save_attempt: Option<u64>,
    subs: HashMap<InputSlot, (EntityId, Subscription)>,
}

#[derive(Default)]
pub struct ProjectSettingsUiState {
    sessions: HashMap<EntityId, SessionState>,
    modal_instance_id: u64,
    save_attempt_id: u64,
}

impl Global for ProjectSettingsUiState {}

pub(crate) fn hrow() -> Div {
    div().flex().flex_row().items_center()
}

pub(crate) fn vcol() -> Div {
    div().flex().flex_col()
}

fn swallow_mouse(el: Stateful<Div>) -> Stateful<Div> {
    el.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
}

pub(crate) fn reset_closed_modal_state(session_id: EntityId, cx: &mut Context<DesktopSession>) {
    let store = cx.default_global::<ProjectSettingsUiState>();
    let entry = store.sessions.entry(session_id).or_default();
    entry.session_seq = 0;
    entry.modal_instance_id = 0;
    entry.pending_save_attempt = None;
    entry.draft = ProjectSettingsDraft::default();
}

fn on_close(el: Stateful<Div>, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    el.on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
        cx.stop_propagation();
        s.close_project_settings(cx);
    }))
}

pub(crate) fn modal_input(slot: InputSlot, cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let (key, placeholder, monospace, font_size, submit_on_enter) = INPUT_SPECS[slot as usize];
    let cfg = TextInputConfig {
        monospace,
        font_size,
        line_height: 18.0,
        submit_on_enter,
        ..TextInputConfig::single_line(placeholder)
    };
    input_for(key, cfg, cx)
}

pub fn project_settings_rect(layout: &LayoutRects) -> Rect {
    let w = PROJECT_SETTINGS_W.min((layout.window.w - 48.0).max(360.0));
    let h = PROJECT_SETTINGS_MAX_H.min((layout.window.h - 64.0).max(320.0));
    Rect::new(
        ((layout.window.w - w) / 2.0).max(12.0).round(),
        ((layout.window.h - h) / 2.0).max(12.0).round(),
        w.round(),
        h.round(),
    )
}

fn hydrate_draft(
    draft: &mut ProjectSettingsDraft,
    project_id: &str,
    project_name: &str,
    revision: u64,
    settings: Option<&v1::ProjectSettings>,
) {
    let favicon_path = settings.map(|s| s.favicon_path.clone()).unwrap_or_default();
    let tracked_folders = settings
        .map(|s| s.tracked_folders.clone())
        .unwrap_or_default();
    let archived = settings.is_some_and(|s| s.archived);
    *draft = ProjectSettingsDraft {
        project_id: project_id.to_owned(),
        base_revision: revision,
        last_seen_revision: revision,
        was_open: true,
        name: project_name.to_owned(),
        lucide_name: "folder".to_owned(),
        emoji: "🚀".to_owned(),
        monogram: project_monogram(project_name),
        favicon_path: favicon_path.clone(),
        tracked_folders: tracked_folders.clone(),
        archived,
        ..Default::default()
    };
    match settings
        .and_then(|s| s.icon.as_ref())
        .and_then(|i| i.kind.as_ref())
    {
        Some(v1::project_icon::Kind::Lucide(l)) => {
            draft.mode = ProjectIconMode::Lucide;
            draft.lucide_name = l.name.clone();
            draft.color = ProjectColor::from_key(&l.color).unwrap_or_default();
        }
        Some(v1::project_icon::Kind::Emoji(e)) => {
            draft.mode = ProjectIconMode::Emoji;
            draft.emoji = e.emoji.clone();
            draft.color = ProjectColor::from_key(&e.color).unwrap_or_default();
        }
        Some(v1::project_icon::Kind::Monogram(m)) => {
            draft.mode = ProjectIconMode::Monogram;
            draft.monogram = m.text.clone();
            draft.color = ProjectColor::from_key(&m.color).unwrap_or_default();
        }
        None => {}
    }
    draft.baseline = ProjectSettingsBaseline {
        name: project_name.to_owned(),
        icon: icon_picker::draft_icon(draft, None),
        favicon_path,
        archived,
        tracked_folders,
    };
    draft.sync_dirty_flags();
}

pub fn draft_for_session(
    session_id: EntityId,
    cx: &mut Context<DesktopSession>,
) -> ProjectSettingsDraft {
    cx.default_global::<ProjectSettingsUiState>()
        .sessions
        .entry(session_id)
        .or_default()
        .draft
        .clone()
}

pub fn mutate_draft(
    session_id: EntityId,
    cx: &mut Context<DesktopSession>,
    f: impl FnOnce(&mut ProjectSettingsDraft),
) {
    let store = cx.default_global::<ProjectSettingsUiState>();
    let draft = &mut store.sessions.entry(session_id).or_default().draft;
    if draft.saving {
        return;
    }
    f(draft);
    draft.sync_dirty_flags();
}

pub fn project_settings_modal_instance_id(
    session_id: EntityId,
    cx: &mut Context<DesktopSession>,
) -> u64 {
    cx.default_global::<ProjectSettingsUiState>()
        .sessions
        .get(&session_id)
        .map_or(0, |st| st.modal_instance_id)
}

pub fn pending_save_attempt_id(
    session_id: EntityId,
    cx: &mut Context<DesktopSession>,
) -> Option<u64> {
    cx.default_global::<ProjectSettingsUiState>()
        .sessions
        .get(&session_id)
        .and_then(|st| st.pending_save_attempt)
}

fn bind_slot(
    session_id: EntityId,
    slot: InputSlot,
    input: &Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) {
    let input_id = input.entity_id();
    let store = cx.default_global::<ProjectSettingsUiState>();
    let entry = store.sessions.entry(session_id).or_default();
    if entry.subs.get(&slot).is_some_and(|(id, _)| *id == input_id) {
        return;
    }
    let sub = cx.subscribe(input, move |s, input, ev: &TextInputEvent, cx| {
        if s.project_settings_project_id.is_none() {
            return;
        }
        match ev {
            TextInputEvent::Change(text) => {
                let cur = draft_for_session(session_id, cx);
                if cur.saving {
                    let frozen = match slot {
                        InputSlot::FaviconPath => cur.favicon_path,
                        InputSlot::Emoji => cur.emoji,
                        InputSlot::Monogram => cur.monogram,
                        InputSlot::FolderName => cur.new_folder_name,
                        InputSlot::FolderPath => cur.new_folder_path,
                    };
                    input.update(cx, |i, cx| i.sync_external(&frozen, cx));
                    return;
                }
                let next = if slot == InputSlot::Monogram {
                    let clamped: String = text.chars().take(3).collect();
                    if clamped != *text {
                        input.update(cx, |i, cx| i.sync_external(&clamped, cx));
                    }
                    clamped
                } else {
                    text.clone()
                };
                mutate_draft(session_id, cx, |d| {
                    match slot {
                        InputSlot::FaviconPath => d.favicon_path = next,
                        InputSlot::Emoji => d.emoji = next,
                        InputSlot::Monogram => d.monogram = next,
                        InputSlot::FolderName => d.new_folder_name = next,
                        InputSlot::FolderPath => d.new_folder_path = next,
                    }
                    d.error = None;
                });
                cx.notify();
            }
            TextInputEvent::Submit | TextInputEvent::SecondarySubmit
                if matches!(slot, InputSlot::FolderName | InputSlot::FolderPath)
                    && !draft_for_session(session_id, cx).saving =>
            {
                folders::add_draft_folder(session_id, cx);
            }
            _ => {}
        }
    });
    let store = cx.default_global::<ProjectSettingsUiState>();
    store
        .sessions
        .entry(session_id)
        .or_default()
        .subs
        .insert(slot, (input_id, sub));
}

pub fn sync_project_settings_lifecycle(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let sid = cx.entity_id();
    let Some(pid) = session.project_settings_project_id.as_deref() else {
        if draft_for_session(sid, cx).was_open {
            reset_closed_modal_state(sid, cx);
        }
        return;
    };
    let inputs: Vec<_> = INPUT_SLOTS
        .into_iter()
        .map(|slot| {
            let input = modal_input(slot, cx);
            bind_slot(sid, slot, &input, cx);
            (slot, input)
        })
        .collect();
    let project = session.project_by_id(pid);
    let rev = project
        .as_ref()
        .and_then(|p| p.r#ref.as_ref())
        .map_or(0, |r| r.revision);
    let cur = draft_for_session(sid, cx);
    let cur_seq = cx
        .default_global::<ProjectSettingsUiState>()
        .sessions
        .get(&sid)
        .map_or(0, |st| st.session_seq);
    let opening_or_switched =
        !cur.was_open || cur.project_id != pid || cur_seq != session.project_settings_session_seq;
    let revision_bumped = !opening_or_switched && cur.last_seen_revision != rev;
    let has_unsaved_edits =
        cur.is_dirty() || !cur.new_folder_name.is_empty() || !cur.new_folder_path.is_empty();

    if opening_or_switched || (revision_bumped && !cur.saving && !has_unsaved_edits) {
        let name = project
            .as_ref()
            .map(|p| p.name.trim())
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| project_display_name(pid));
        let store = cx.default_global::<ProjectSettingsUiState>();
        if opening_or_switched {
            store.modal_instance_id = store.modal_instance_id.wrapping_add(1).max(1);
            let next_instance_id = store.modal_instance_id;
            let entry = store.sessions.entry(sid).or_default();
            entry.session_seq = session.project_settings_session_seq;
            entry.modal_instance_id = next_instance_id;
            entry.pending_save_attempt = None;
        }
        hydrate_draft(
            &mut store.sessions.entry(sid).or_default().draft,
            pid,
            &name,
            rev,
            project.as_ref().and_then(|p| p.settings.as_ref()),
        );
        let synced = draft_for_session(sid, cx);
        for (slot, input) in inputs {
            let val = match slot {
                InputSlot::FaviconPath => synced.favicon_path.as_str(),
                InputSlot::Emoji => synced.emoji.as_str(),
                InputSlot::Monogram => synced.monogram.as_str(),
                InputSlot::FolderName | InputSlot::FolderPath => "",
            };
            input.update(cx, |i, cx| i.sync_external(val, cx));
        }
    } else if revision_bumped && !cur.saving && has_unsaved_edits {
        mutate_draft(sid, cx, |d| {
            d.last_seen_revision = rev;
            d.stale_remote_notice = Some(
                "Project updated remotely while editing. Save may conflict, or cancel to reload."
                    .to_owned(),
            );
        });
    }
}

pub fn build_settings_patch(
    draft: &ProjectSettingsDraft,
) -> Result<Option<ProjectSettingsPatch>, String> {
    if !draft.is_dirty() {
        return Ok(None);
    }
    let name = draft.name_dirty.then(|| draft.name.trim().to_owned());
    let archived = draft.archived_dirty.then_some(draft.archived);
    let set_icon = draft.icon_dirty;
    let icon = if set_icon {
        icon_picker::draft_icon(draft, None)
    } else {
        None
    };
    let favicon_path = draft
        .favicon_path_dirty
        .then(|| draft.favicon_path.trim().to_owned());
    let set_tracked_folders = draft.folders_dirty;
    let tracked_folders = if set_tracked_folders {
        draft.tracked_folders.clone()
    } else {
        Vec::new()
    };
    akort_client::Command::update_project(
        None,
        name.clone(),
        archived,
        set_icon,
        icon.clone(),
        favicon_path.clone(),
        set_tracked_folders,
        tracked_folders.clone(),
    )
    .map_err(|err| err.to_string())?;
    Ok(Some(ProjectSettingsPatch {
        name,
        archived,
        set_icon,
        icon,
        favicon_path,
        set_tracked_folders,
        tracked_folders,
    }))
}

pub fn validate_draft(draft: &ProjectSettingsDraft) -> Result<v1::ProjectSettings, String> {
    let _ = build_settings_patch(draft)?;
    Ok(v1::ProjectSettings {
        archived: draft.archived,
        icon: icon_picker::draft_icon(draft, None),
        favicon_path: draft.favicon_path.trim().to_owned(),
        tracked_folders: draft.tracked_folders.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_save_receipt(
    session: &mut DesktopSession,
    sid: EntityId,
    pid: &str,
    expected_session_seq: u64,
    expected_modal_instance_id: u64,
    expected_save_attempt_id: u64,
    result: Result<(), String>,
    cx: &mut Context<DesktopSession>,
) {
    let matches_attempt = session.project_settings_project_id.as_deref() == Some(pid)
        && session.project_settings_session_seq == expected_session_seq
        && cx
            .default_global::<ProjectSettingsUiState>()
            .sessions
            .get(&sid)
            .is_some_and(|st| {
                st.session_seq == expected_session_seq
                    && st.modal_instance_id == expected_modal_instance_id
                    && st.pending_save_attempt == Some(expected_save_attempt_id)
            });
    if !matches_attempt {
        return;
    }
    match result {
        Ok(()) => {
            session.close_project_settings(cx);
        }
        Err(msg) => {
            let store = cx.default_global::<ProjectSettingsUiState>();
            let entry = store.sessions.entry(sid).or_default();
            entry.pending_save_attempt = None;
            entry.draft.saving = false;
            entry.draft.error = Some(msg);
            cx.notify();
        }
    }
}

pub fn save_project_settings(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let Some(pid) = session.project_settings_project_id.clone() else {
        return;
    };
    let sid = cx.entity_id();
    let draft = draft_for_session(sid, cx);
    if draft.saving {
        return;
    }
    match build_settings_patch(&draft) {
        Ok(None) => {
            session.close_project_settings(cx);
        }
        Ok(Some(patch)) => {
            let expected_revision = Some(draft.base_revision);
            let pid_for_cb = pid.clone();
            let expected_session_seq = session.project_settings_session_seq;
            let (expected_modal_instance_id, expected_save_attempt_id) = {
                let store = cx.default_global::<ProjectSettingsUiState>();
                store.save_attempt_id = store.save_attempt_id.wrapping_add(1).max(1);
                let attempt_id = store.save_attempt_id;
                let entry = store.sessions.entry(sid).or_default();
                entry.session_seq = expected_session_seq;
                entry.pending_save_attempt = Some(attempt_id);
                entry.draft.saving = true;
                entry.draft.error = None;
                (entry.modal_instance_id, attempt_id)
            };
            cx.notify();
            session.update_project_settings_with_callback(
                pid,
                patch.name,
                patch.archived,
                patch.set_icon,
                patch.icon,
                patch.favicon_path,
                patch.set_tracked_folders,
                patch.tracked_folders,
                expected_revision,
                cx,
                move |session, result, cx| {
                    apply_save_receipt(
                        session,
                        sid,
                        &pid_for_cb,
                        expected_session_seq,
                        expected_modal_instance_id,
                        expected_save_attempt_id,
                        result,
                        cx,
                    );
                },
            );
        }
        Err(msg) => {
            mutate_draft(sid, cx, |d| d.error = Some(msg));
            cx.notify();
        }
    }
}

fn modal_header(name: &str, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let close = on_close(
        hrow()
            .id("project-settings-close")
            .flex_none()
            .justify_center()
            .size(px(26.0))
            .rounded(px(theme::radius::BTN))
            .hover(|s| s.bg(theme::RAISED))
            .cursor_pointer()
            .tooltip(components::tooltip_with_shortcut("Close", "Esc"))
            .child(components::icon("x", 14.0, theme::MUTED)),
        cx,
    );
    hrow()
        .flex_none()
        .justify_between()
        .h(px(44.0))
        .px(px(16.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            hrow()
                .gap(px(8.0))
                .min_w_0()
                .child(components::icon("settings", 14.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Project Settings")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        format!("· {name}"),
                    )
                    .truncate(),
                ),
        )
        .child(close)
}

fn render_archive_row(
    sid: EntityId,
    archived: bool,
    saving: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (title, btn_label) = if archived {
        ("Project is archived", "Unarchive Project")
    } else {
        ("Archive project", "Archive Project")
    };
    let toggle = if saving {
        components::disabled_cta(
            "project-settings-archive-toggle",
            btn_label,
            "Saving project settings…",
        )
        .flex_none()
        .opacity(0.55)
        .into_any_element()
    } else {
        components::secondary_button("project-settings-archive-toggle", btn_label)
            .flex_none()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                mutate_draft(sid, cx, |d| {
                    d.archived = !d.archived;
                    d.error = None;
                });
                cx.notify();
            }))
            .into_any_element()
    };
    hrow()
        .justify_between()
        .gap(px(12.0))
        .p(px(12.0))
        .rounded(px(theme::radius::INPUT))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            vcol()
                .gap(px(3.0))
                .min_w_0()
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, title)
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Threads and files on disk are kept",
                )),
        )
        .child(toggle)
}

pub fn render_project_settings_modal(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(pid) = session.project_settings_project_id.as_deref() else {
        return div().into_any_element();
    };
    let (bump, sid, rect) = (
        layout.type_bump,
        cx.entity_id(),
        project_settings_rect(layout),
    );
    let project_name = session
        .project_by_id(pid)
        .map(|p| p.name.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| project_display_name(pid));
    let draft = draft_for_session(sid, cx);

    let mut footer = vcol()
        .flex_none()
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::NAV);
    if let Some(notice) = draft.stale_remote_notice.as_deref() {
        footer = footer.child(
            hrow()
                .id("project-settings-stale-notice")
                .gap(px(8.0))
                .px(px(16.0))
                .py(px(8.0))
                .bg(theme::STATUS_WARN)
                .border_b_1()
                .border_color(theme::RECONNECT.alpha(0.35))
                .child(components::icon("triangle-alert", 13.0, theme::RECONNECT))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::RECONNECT,
                    notice.to_owned(),
                )),
        );
    }
    if let Some(err) = draft.error.as_deref() {
        footer = footer.child(
            hrow()
                .id("project-settings-error")
                .gap(px(8.0))
                .px(px(16.0))
                .py(px(8.0))
                .bg(theme::STATUS_RED)
                .border_b_1()
                .border_color(theme::DANGER.alpha(0.35))
                .child(components::icon("triangle-alert", 13.0, theme::DANGER))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::DANGER,
                    err.to_owned(),
                )),
        );
    }
    let cancel_btn = on_close(
        components::secondary_button("project-settings-cancel", "Cancel"),
        cx,
    );
    let save_btn = if draft.saving {
        components::disabled_cta(
            "project-settings-save-pending",
            "Saving…",
            "Saving project settings…",
        )
        .into_any_element()
    } else {
        components::primary_button("project-settings-save", "Save Changes")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                save_project_settings(s, cx);
            }))
            .into_any_element()
    };
    footer = footer.child(
        hrow()
            .justify_end()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(10.0))
            .child(cancel_btn)
            .child(save_btn),
    );

    let body = vcol()
        .id("project-settings-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .gap(px(16.0))
        .p(px(16.0))
        .child(icon_picker::render_icon_picker_section(
            session,
            pid,
            &project_name,
            &draft,
            bump,
            cx,
        ))
        .child(components::hairline_h())
        .child(folders::render_tracked_folders_section(&draft, bump, cx))
        .child(components::hairline_h())
        .child(render_archive_row(
            sid,
            draft.archived,
            draft.saving,
            bump,
            cx,
        ));
    let card = vcol()
        .key_context("ProjectSettingsModal")
        .size_full()
        .rounded(px(theme::radius::CARD))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .shadow_lg()
        .overflow_hidden()
        .child(modal_header(&project_name, bump, cx))
        .child(body)
        .child(footer);

    let scrim = on_close(
        swallow_mouse(components::scrim(
            "project-settings-scrim",
            theme::SCRIM_ALPHA,
        )),
        cx,
    );
    div()
        .absolute()
        .inset_0()
        .child(scrim)
        .child(swallow_mouse(placed(rect).id("project-settings-card").occlude()).child(card))
        .into_any_element()
}
