//! Window-level layers: recovery banner, ⌘K palette (L6), route picker, new-thread/account popovers, toasts and agent context menu (L5).

use std::collections::HashMap;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FocusHandle, FontWeight, Global,
    InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, WindowId, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutRects, Rect};
use akort_ui_kit::shortcuts::DismissTarget;
use akort_ui_kit::surface::placed;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::{
    CommandCenterView, DesktopSession, DetailsSubView, ManagementView, PanelTab, SettingsAnchor,
    SettingsPage,
};
use akort_ui_settings::settings::{self, SearchTarget};

mod account_popover;
mod action_prompt;
mod context_menu;
mod covers;
mod folder_picker;
mod import_modal;
mod new_thread;
mod palette_items;
mod palette_settings;
mod palette_view;
mod recovery_banner;
mod route_picker;
#[cfg(test)]
mod tests;
mod thread_recency;
mod toasts;

pub(crate) use action_prompt::prompt_severity;
pub use context_menu::handle_context_menu_key_for_window;
pub(crate) use covers::Covers;
pub(crate) use folder_picker::{
    next_project_id, resolve_selected_project, validate_submission_selection,
};
pub use new_thread::{
    ProjectChoice, available_projects, new_thread_error, selected_new_thread_folders,
    selected_new_thread_project_id, submit_new_thread, toggle_new_thread_folder,
};
pub(crate) use new_thread::{
    ThreadMode, available_environments, available_starting_routes, available_worktrees,
    should_clear_new_thread_prompt,
};

pub(crate) use akort_ui_session::project_index::project_display_name;
pub use palette_items::build_palette_sections;
use palette_view::footer_hint;

pub const PALETTE_W: f32 = 640.0;
pub const PALETTE_MAX_H: f32 = 480.0;
pub const IMPORT_MODAL_W: f32 = 880.0;
pub const IMPORT_MODAL_MAX_H: f32 = 776.0;
pub const ROUTE_PICKER_W: f32 = 532.0;
pub const ROUTE_PICKER_H: f32 = 590.0;
pub const MENU_W: f32 = 256.0;
pub const MENU_H: f32 = 304.0;

const PALETTE_INPUT_KEY: &str = "command-palette-search";

#[derive(Default)]
struct OverlayUiStore {
    sessions: HashMap<EntityId, SessionOverlayState>,
}

impl Global for OverlayUiStore {}

#[derive(Default)]
struct SessionOverlayState {
    palette_selected_index: usize,
    palette_was_open: bool,
    palette_sub: Option<(EntityId, Subscription)>,
    new_thread: new_thread::NewThreadState,
    route_picker: route_picker::RoutePickerState,
    account_was_open: bool,
    account_open_gen: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AutoFocusSlot {
    NewThread,
    RoutePicker,
}

impl SessionOverlayState {
    pub(super) fn needs_focus(&self, slot: AutoFocusSlot) -> bool {
        match slot {
            AutoFocusSlot::NewThread => self.new_thread.pending_focus,
            AutoFocusSlot::RoutePicker => self.route_picker.pending_focus,
        }
    }

    pub(super) fn clear_needs_focus(&mut self, slot: AutoFocusSlot) {
        match slot {
            AutoFocusSlot::NewThread => self.new_thread.pending_focus = false,
            AutoFocusSlot::RoutePicker => self.route_picker.pending_focus = false,
        }
    }
}

pub(super) fn auto_focus_hook(
    focus_handle: FocusHandle,
    session_id: EntityId,
    slot: AutoFocusSlot,
) -> gpui::Canvas<()> {
    gpui::canvas(
        move |_bounds, window, cx| {
            let should_focus = cx
                .try_global::<OverlayUiStore>()
                .and_then(|store| store.sessions.get(&session_id))
                .is_some_and(|s| s.needs_focus(slot))
                // It waits below a lightbox, which keeps its keys.
                && !is_lightbox_open_for_window(
                    Some(window.window_handle().window_id()),
                    true,
                    cx,
                );
            if should_focus {
                if let Some(state) = cx
                    .global_mut::<OverlayUiStore>()
                    .sessions
                    .get_mut(&session_id)
                {
                    state.clear_needs_focus(slot);
                }
                window.focus(&focus_handle, cx);
            }
        },
        |_, _, _, _| {},
    )
    .size(px(0.0))
}

/// Palette rect: centered, 18% from the top, max height min(480, 60% of height).
pub fn palette_rect(layout: &LayoutRects) -> Rect {
    let window = layout.window;
    let h = PALETTE_MAX_H.min(window.h * 0.6);
    Rect::new(
        ((window.w - PALETTE_W) / 2.0).round(),
        (window.h * 0.18).round(),
        PALETTE_W,
        h,
    )
}

/// Import modal rect: centered, bounded to window margins.
pub fn import_modal_rect(layout: &LayoutRects) -> Rect {
    let window = layout.window;
    let w = IMPORT_MODAL_W.min((window.w - 48.0).max(360.0));
    let h = IMPORT_MODAL_MAX_H.min((window.h - 48.0).max(320.0));
    Rect::new(
        ((window.w - w) / 2.0).max(12.0).round(),
        ((window.h - h) / 2.0).max(12.0).round(),
        w.round(),
        h.round(),
    )
}

pub fn is_lightbox_open_for_window(
    window_id: Option<WindowId>,
    is_main_window: bool,
    cx: &gpui::App,
) -> bool {
    akort_ui_chat::agent_chat::overlays::is_media_overlay_open_for_window(window_id, cx)
        || (is_main_window
            && window_id.is_some()
            && akort_ui_chat::agent_chat::overlays::is_media_overlay_open_for_window(None, cx))
}

/// The slots a lightbox of the main window can be in: its own, or the one of callers that know no window.
fn main_lightbox_slots(window_id: WindowId) -> [Option<WindowId>; 2] {
    [Some(window_id), None]
}

/// Leaves the focus of lightboxes in the main window to its shell, until the shell calls `release_lightbox_focus`.
pub(crate) fn own_lightbox_focus(window_id: WindowId, cx: &mut gpui::App) {
    for slot in main_lightbox_slots(window_id) {
        akort_ui_chat::agent_chat::overlays::let_shell_own_focus(slot, cx);
    }
}

pub(crate) fn release_lightbox_focus(window_id: WindowId, cx: &mut gpui::App) {
    for slot in main_lightbox_slots(window_id) {
        akort_ui_chat::agent_chat::overlays::release_shell_focus(slot, cx);
    }
}

/// The handle that has the zoom keys of the open lightbox of the main window.
pub(crate) fn lightbox_focus(window_id: WindowId, cx: &gpui::App) -> Option<FocusHandle> {
    let mut slots = main_lightbox_slots(window_id).into_iter();
    slots.find_map(|slot| akort_ui_chat::agent_chat::overlays::open_media_overlay_focus(slot, cx))
}

pub fn close_lightbox_in_window(
    window_id: Option<WindowId>,
    is_main_window: bool,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    if akort_ui_chat::agent_chat::overlays::is_media_overlay_open_for_window(window_id, cx) {
        akort_ui_chat::agent_chat::overlays::close_media_overlays_in_window(window_id, window, cx);
    }
    if is_main_window
        && window_id.is_some()
        && akort_ui_chat::agent_chat::overlays::is_media_overlay_open_for_window(None, cx)
    {
        akort_ui_chat::agent_chat::overlays::close_media_overlays_in_window(None, window, cx);
    }
}

/// Route picker rect: anchored above the composer or centered when space is tight.
pub fn route_picker_rect(layout: &LayoutRects) -> Rect {
    let window = layout.window;
    let w = ROUTE_PICKER_W.min((window.w - 32.0).max(320.0));
    let h = ROUTE_PICKER_H.min((window.h - 96.0).max(280.0));
    let x = layout
        .composer
        .x
        .max(16.0)
        .min((window.w - w - 16.0).max(16.0));
    let y = (layout.composer.y - h - 8.0)
        .max(layout.chrome.bottom() + 12.0)
        .min((window.h - h - 16.0).max(12.0));
    Rect::new(x.round(), y.round(), w.round(), h.round())
}

/// Context menu rect at `position`, flipped and clamped to stay inside the window.
pub fn menu_rect(layout: &LayoutRects, position: (f32, f32), height: f32) -> Rect {
    let window = layout.window;
    let max_x = (window.w - MENU_W).max(0.0);
    let max_y = (window.h - height).max(0.0);
    let x = if position.0 + MENU_W > window.w {
        position.0 - MENU_W
    } else {
        position.0
    };
    let y = if position.1 + height > window.h {
        position.1 - height
    } else {
        position.1
    };
    Rect::new(x.clamp(0.0, max_x), y.clamp(0.0, max_y), MENU_W, height)
}

pub(super) fn overlay_keycap(label: impl Into<SharedString>) -> Div {
    div()
        .font_family(theme::FONT_MONO)
        .text_size(px(theme::size::MONO_COUNTER))
        .font_weight(FontWeight::MEDIUM)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(20.0))
        .min_w(px(20.0))
        .px(px(5.0))
        .rounded(px(theme::radius::CHIP))
        .bg(theme::LIP)
        .text_color(theme::BODY)
        .child(label.into())
}

fn context_menu_visible_in_window(
    menu: &akort_ui_session::session::ContextMenuState,
    window_id: Option<WindowId>,
    is_main_window: bool,
) -> bool {
    window_id.map_or(is_main_window, |id| menu.matches_window(id, is_main_window))
}

/// Draws open overlay layers scoped to one window so pop-outs never mirror main-window or sibling overlays.
pub fn render_overlays_for_window(
    session: &DesktopSession,
    layout: &LayoutRects,
    window_id: Option<WindowId>,
    is_main_window: bool,
    palette_focus: Option<&FocusHandle>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if is_main_window {
        return render_main_overlays(
            session,
            layout,
            window_id,
            palette_focus,
            None,
            &Covers::default(),
            cx,
        );
    }
    #[cfg(test)]
    akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Overlays);
    stack(render_context_layer(session, layout, window_id, false, cx))
}

/// Draws every layer above the Command Center drawer from bottom to top; `shell_menu` is the open header menu.
pub(crate) fn render_main_overlays(
    session: &DesktopSession,
    layout: &LayoutRects,
    window_id: Option<WindowId>,
    palette_focus: Option<&FocusHandle>,
    mut shell_menu: Option<AnyElement>,
    covers: &Covers,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Overlays);
    covers.begin_render();
    sync_palette_lifecycle(session, cx);
    new_thread::sync_new_thread_lifecycle(session, cx);
    route_picker::sync_route_picker_lifecycle(session, cx);
    let account_open_gen = sync_account_popover_lifecycle(session, cx);

    let mut layers: Vec<AnyElement> = Vec::new();
    for target in DismissTarget::LAYERS.into_iter().rev() {
        match target {
            DismissTarget::RecoveryDrawer => {
                layers.extend(render_banners(session, layout, covers, cx))
            }
            DismissTarget::ShellDropdown => layers.extend(shell_menu.take()),
            DismissTarget::ActionPromptModal => {
                layers.extend(action_prompt::render_action_prompt_modal(
                    session, layout, cx,
                ));
            }
            DismissTarget::ImportModal if session.import_modal_open => {
                layers.push(render_import_scrim(cx));
                layers.push(import_modal::render_import_modal(session, layout, cx));
            }
            DismissTarget::CommandPalette if session.command_palette_open => {
                layers.push(render_palette_scrim(cx));
                layers.push(palette_view::render_command_palette(
                    session,
                    layout,
                    palette_focus,
                    cx,
                ));
            }
            DismissTarget::RoutePicker if session.route_picker_open => {
                layers.push(route_picker::render_route_picker(session, layout, cx));
            }
            DismissTarget::NewThreadPopover if session.new_thread_popover_open => {
                layers.push(new_thread::render_new_thread_popover(session, layout, cx));
            }
            DismissTarget::AccountPopover if session.account_popover_open => {
                layers.push(account_popover::render_account_popover(
                    session,
                    layout,
                    account_open_gen,
                    cx,
                ));
            }
            DismissTarget::ContextMenu => {
                if !session.toasts.is_empty() {
                    layers.push(toasts::render_toasts(session, layout, covers, cx));
                }
                layers.extend(render_context_layer(session, layout, window_id, true, cx));
            }
            DismissTarget::ImportModal
            | DismissTarget::CommandPalette
            | DismissTarget::RoutePicker
            | DismissTarget::NewThreadPopover
            | DismissTarget::AccountPopover => {}
            // Painted below this host, by the drawer's own region and by the page.
            DismissTarget::CommandCenterDrawer
            | DismissTarget::QueueEditor
            | DismissTarget::SettingsMenu
            | DismissTarget::SettingsSearch
            | DismissTarget::SidebarDrawer
            | DismissTarget::Settings
            | DismissTarget::ManagementView
            | DismissTarget::InlineAgent
            | DismissTarget::FocusedSubtree
            | DismissTarget::SelectedAgent => {}
        }
    }
    // Escape closes a lightbox before every other layer.
    layers.extend(render_lightbox(session, layout, window_id, cx));
    stack(layers)
}

fn stack(layers: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    let mut layers = layers.into_iter().peekable();
    if layers.peek().is_none() {
        return div().into_any_element();
    }
    let host = div().absolute().left(px(0.0)).top(px(0.0)).size_full();
    host.children(layers).into_any_element()
}

fn render_banners(
    session: &DesktopSession,
    layout: &LayoutRects,
    covers: &Covers,
    cx: &mut Context<DesktopSession>,
) -> impl Iterator<Item = AnyElement> + use<> {
    let recovery = session.shown_recovery_banner();
    let banner = recovery
        .as_ref()
        .map(|banner| recovery_banner::render_recovery_banner(session, layout, banner, covers, cx));
    let prompt =
        action_prompt::render_action_prompt_banner(session, layout, recovery.as_ref(), covers, cx);
    banner.into_iter().chain(prompt)
}

fn render_import_scrim(cx: &mut Context<DesktopSession>) -> AnyElement {
    components::scrim("import-modal-scrim", theme::SCRIM_ALPHA)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            s.close_import_modal(cx);
        }))
        .into_any_element()
}

fn render_palette_scrim(cx: &mut Context<DesktopSession>) -> AnyElement {
    let session_id = cx.entity_id();
    components::scrim("palette-scrim", theme::SCRIM_ALPHA)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            set_palette_selected_index(session_id, 0, cx);
            s.toggle_command_palette(cx);
        }))
        .into_any_element()
}

/// Lightboxes that the chat is not already mounting for the same window slot.
fn render_lightbox(
    session: &DesktopSession,
    layout: &LayoutRects,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> impl Iterator<Item = AnyElement> + use<> {
    use akort_ui_chat::agent_chat::overlays::render_active_media_overlay_for_window as render;
    let full_page = session.full_page_open();
    let bump = layout.type_bump;
    let own = full_page.then(|| render(window_id, bump, cx)).flatten();
    let is_shared = window_id.is_some() || (!full_page && session.main_window_id.is_some());
    let shared = is_shared.then(|| render(None, bump, cx)).flatten();
    own.into_iter().chain(shared)
}

fn render_context_layer(
    session: &DesktopSession,
    layout: &LayoutRects,
    window_id: Option<WindowId>,
    is_main_window: bool,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let visible = |menu: &&akort_ui_session::session::ContextMenuState| {
        context_menu_visible_in_window(menu, window_id, is_main_window)
    };
    let Some(menu) = session.context_menu.as_ref().filter(visible) else {
        return Vec::new();
    };
    let backdrop = placed(layout.window)
        .id("context-menu-backdrop")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let is_shown = s
                .context_menu
                .as_ref()
                .is_some_and(|m| context_menu_visible_in_window(m, window_id, is_main_window));
            if is_shown {
                s.context_menu = None;
                cx.notify();
            }
        }));
    let menu =
        context_menu::render_context_menu(session, layout, menu, window_id, is_main_window, cx);
    vec![backdrop.into_any_element(), menu.into_any_element()]
}

fn sync_account_popover_lifecycle(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> u64 {
    let session_id = cx.entity_id();
    let store = cx.default_global::<OverlayUiStore>();
    let state = store.sessions.entry(session_id).or_default();
    if session.account_popover_open && !state.account_was_open {
        state.account_was_open = true;
        state.account_open_gen = state.account_open_gen.wrapping_add(1);
    } else if !session.account_popover_open && state.account_was_open {
        state.account_was_open = false;
    }
    state.account_open_gen
}

const SCOPE_CHIPS: [(&str, &str); 6] = [
    (">", "> Commands"),
    ("@", "@ Agents"),
    ("#", "# PRs"),
    ("t:", "t: Threads"),
    ("~", "~ Harnesses"),
    ("d:", "d: Docs"),
];

fn active_scope(query: &str) -> (Option<&'static str>, &str) {
    let trimmed = query.trim_start();
    for (prefix, _) in SCOPE_CHIPS {
        if prefix == "t:" {
            if let Some(rest) = trimmed
                .strip_prefix("t:")
                .or_else(|| trimmed.strip_prefix("T:"))
            {
                return (Some("t:"), rest.trim_start());
            }
        } else if prefix == "d:" {
            if let Some(rest) = trimmed
                .strip_prefix("d:")
                .or_else(|| trimmed.strip_prefix("D:"))
            {
                return (Some("d:"), rest.trim_start());
            }
        } else if let Some(rest) = trimmed.strip_prefix(prefix) {
            return (Some(prefix), rest.trim_start());
        }
    }
    (None, trimmed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    SelectThread(String),
    OpenAgentInline(String),
    OpenPr(String),
    OpenNeedsYou,
    /// By harness key.
    OpenProvider(String),
    /// By account id.
    OpenAccount(String),
    OpenAccounts,
    OpenModels,
    OpenNewThread,
    OpenNewThreadForProject(String),
    OpenProjectSettings(String),
    OpenCreateProject,
    OpenDocs,
    OpenSchedules,
    NewSchedule,
    SelectSchedule(String),
    OpenImportModal,
    OpenDesignInspector,
    OpenSettings,
    OpenSetting(SearchTarget),
    OpenDetailsStages,
    OpenRoutePicker,
    TogglePauseTree,
    RegenerateMissionTitle,
    ClearContext,
}

struct PaletteProjectIcon {
    id: String,
    name: String,
    settings: Option<v1::ProjectSettings>,
    revision: u64,
}

pub struct PaletteEntry {
    pub id: String,
    pub icon: &'static str,
    pub icon_color: theme::Token,
    project_icon: Option<PaletteProjectIcon>,
    pub title: String,
    pub status: Option<AgentState>,
    pub shortcut: Option<SharedString>,
    pub metric: String,
    pub breadcrumb: String,
    pub action: PaletteAction,
}

fn active_context_thread_id(session: &DesktopSession) -> Option<String> {
    session
        .inline_agent
        .as_ref()
        .map(|t| t.thread_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| session.coordinator_thread_id())
}

fn palette_selected_index(session_id: EntityId, cx: &mut Context<DesktopSession>) -> usize {
    cx.default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .palette_selected_index
}

fn set_palette_selected_index(session_id: EntityId, idx: usize, cx: &mut Context<DesktopSession>) {
    cx.default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .palette_selected_index = idx;
}

fn step_palette_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let clamped = current.min(len - 1);
    if delta < 0 {
        if clamped == 0 { len - 1 } else { clamped - 1 }
    } else {
        (clamped + 1) % len
    }
}

fn move_palette_selection(
    session_id: EntityId,
    delta: isize,
    len: usize,
    cx: &mut Context<DesktopSession>,
) -> usize {
    let cur = palette_selected_index(session_id, cx);
    let next = step_palette_index(cur, delta, len);
    set_palette_selected_index(session_id, next, cx);
    next
}

fn cycle_palette_scope(query: &mut String, reverse: bool) {
    let (current, rest) = active_scope(query);
    let rest_owned = rest.to_owned();
    let idx = current.and_then(|p| SCOPE_CHIPS.iter().position(|(prefix, _)| *prefix == p));
    let next_scope = if reverse {
        match idx {
            None => Some(SCOPE_CHIPS[SCOPE_CHIPS.len() - 1].0),
            Some(0) => None,
            Some(i) => Some(SCOPE_CHIPS[i - 1].0),
        }
    } else {
        match idx {
            None => Some(SCOPE_CHIPS[0].0),
            Some(i) if i + 1 < SCOPE_CHIPS.len() => Some(SCOPE_CHIPS[i + 1].0),
            Some(_) => None,
        }
    };
    *query = match next_scope {
        Some(prefix) if rest_owned.is_empty() => format!("{prefix} "),
        Some(prefix) => format!("{prefix} {rest_owned}"),
        None => rest_owned,
    };
}

fn palette_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    input_for(
        PALETTE_INPUT_KEY,
        TextInputConfig::single_line("Search threads, agents, PRs, or commands…"),
        cx,
    )
}

fn sync_palette_lifecycle(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let input = palette_input(cx);
    let input_id = input.entity_id();

    let need_sub = {
        let store = cx.default_global::<OverlayUiStore>();
        let state = store.sessions.entry(session_id).or_default();
        state
            .palette_sub
            .as_ref()
            .is_none_or(|(id, _)| *id != input_id)
    };
    if need_sub {
        let sub = cx.subscribe(&input, |session, input, event: &TextInputEvent, cx| {
            if !session.command_palette_open {
                return;
            }
            let session_id = cx.entity_id();
            match event {
                TextInputEvent::Change(text) => {
                    session.command_palette_query = text.clone();
                    set_palette_selected_index(session_id, 0, cx);
                    session.schedule_palette_search(cx);
                    cx.notify();
                }
                TextInputEvent::Up => {
                    let count = palette_settings::actions(session, cx).len();
                    move_palette_selection(session_id, -1, count, cx);
                    cx.notify();
                }
                TextInputEvent::Down => {
                    let count = palette_settings::actions(session, cx).len();
                    move_palette_selection(session_id, 1, count, cx);
                    cx.notify();
                }
                TextInputEvent::Tab(shift) => {
                    cycle_palette_scope(&mut session.command_palette_query, *shift);
                    let synced = session.command_palette_query.clone();
                    input.update(cx, |i, cx| i.sync_external(&synced, cx));
                    set_palette_selected_index(session_id, 0, cx);
                    session.schedule_palette_search(cx);
                    cx.notify();
                }
                TextInputEvent::Submit | TextInputEvent::SecondarySubmit => {
                    let actions = palette_settings::actions(session, cx);
                    if !actions.is_empty() {
                        let idx = palette_selected_index(session_id, cx).min(actions.len() - 1);
                        let action = actions[idx].clone();
                        activate_palette_action(session, action, cx);
                    }
                }
                TextInputEvent::TertiarySubmit => {}
            }
        });
        let store = cx.default_global::<OverlayUiStore>();
        store.sessions.entry(session_id).or_default().palette_sub = Some((input_id, sub));
    }

    let was_open = cx
        .default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .palette_was_open;

    if session.command_palette_open {
        input.update(cx, |i, cx| {
            i.sync_external(&session.command_palette_query, cx)
        });
        if !was_open {
            let store = cx.default_global::<OverlayUiStore>();
            let state = store.sessions.entry(session_id).or_default();
            state.palette_was_open = true;
            state.palette_selected_index = 0;
        }
    } else if was_open {
        input.update(cx, |i, cx| i.sync_external("", cx));
        let store = cx.default_global::<OverlayUiStore>();
        let state = store.sessions.entry(session_id).or_default();
        state.palette_was_open = false;
        state.palette_selected_index = 0;
    }
}

pub fn activate_palette_action(
    session: &mut DesktopSession,
    action: PaletteAction,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    session.command_palette_open = false;
    session.command_palette_query.clear();
    session.reset_palette_search_state();
    let input = palette_input(cx);
    input.update(cx, |i, cx| i.sync_external("", cx));
    set_palette_selected_index(session_id, 0, cx);
    {
        let store = cx.default_global::<OverlayUiStore>();
        store
            .sessions
            .entry(session_id)
            .or_default()
            .palette_was_open = false;
    }

    match action {
        PaletteAction::SelectThread(thread_id) => {
            session.select_mission(thread_id, cx);
        }
        PaletteAction::OpenAgentInline(agent_id) => {
            if let Some(target) = session.resolve_agent_target(&agent_id) {
                session.open_agent_inline(target, cx);
            } else {
                session.selected_agent_id = Some(agent_id);
                session.set_tab(PanelTab::Tree, cx);
            }
        }
        PaletteAction::OpenPr(pr_id) => {
            if !pr_id.is_empty() {
                session.selected_pr_id = pr_id;
            }
            session.set_tab(PanelTab::Prs, cx);
        }
        PaletteAction::OpenNeedsYou => {
            session.center.project = None;
            session.open_command_center(CommandCenterView::NeedsYou, cx);
        }
        PaletteAction::OpenProvider(harness_key) => {
            session.open_settings(SettingsPage::Provider(harness_key), cx);
        }
        PaletteAction::OpenAccount(id) => match session.snapshot.accounts.get(&id) {
            Some(account) => {
                let provider = SettingsPage::Provider(account.harness_key.clone());
                session.open_settings_at(provider, SettingsAnchor::Account(id), cx);
            }
            None => {
                tracing::warn!(account = %id, "a found account is not in this workspace");
                session.open_settings(SettingsPage::Accounts, cx);
            }
        },
        PaletteAction::OpenAccounts => session.open_settings(SettingsPage::Accounts, cx),
        PaletteAction::OpenModels => session.open_settings(SettingsPage::Models, cx),
        PaletteAction::OpenNewThread => {
            session.open_new_thread_popover(cx);
        }
        PaletteAction::OpenNewThreadForProject(project_id) => {
            session.open_new_thread_popover_for(Some(project_id), cx);
        }
        PaletteAction::OpenProjectSettings(project_id) => {
            session.open_project_settings(project_id, cx);
        }
        PaletteAction::OpenCreateProject => {
            session.open_create_project_flow(cx);
        }
        PaletteAction::OpenDocs => {
            session.open_management(Some(ManagementView::Docs), cx);
        }
        PaletteAction::OpenSchedules => {
            session.open_schedules(cx);
        }
        PaletteAction::NewSchedule => {
            session.open_new_schedule_form(cx);
        }
        PaletteAction::SelectSchedule(task_id) => {
            session.select_schedule(task_id, cx);
        }
        PaletteAction::OpenImportModal => {
            session.open_import_modal(cx);
        }
        PaletteAction::OpenDesignInspector => {
            akort_ui_design::design_inspector::open::open_design_inspector(session, None, cx);
        }
        PaletteAction::OpenSettings => {
            session.reopen_settings(cx);
        }
        PaletteAction::OpenSetting(target) => settings::search::activate(session, target, cx),
        PaletteAction::OpenDetailsStages => {
            session.active_details = DetailsSubView::Stages;
            session.set_tab(PanelTab::Details, cx);
        }
        PaletteAction::OpenRoutePicker => {
            session.open_route_picker_for(None, cx);
        }
        PaletteAction::TogglePauseTree => {
            session.pause_or_resume_tree(cx);
        }
        PaletteAction::RegenerateMissionTitle => {
            if !session.active_mission_id.is_empty() {
                let mission_id = session.active_mission_id.clone();
                session.regenerate_mission_title(mission_id, cx);
            }
        }
        PaletteAction::ClearContext => {
            if let Some(thread_id) = active_context_thread_id(session) {
                session.clear_context_for_thread(thread_id, cx);
            }
        }
    }
}

fn capitalize_role(role: &str) -> String {
    let mut chars = role.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => "Agent".to_owned(),
    }
}
