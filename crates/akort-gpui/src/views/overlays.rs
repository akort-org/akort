//! Window-level layers: recovery banner, ⌘K palette (L6), route picker, new-thread/account popovers, toasts and agent context menu (L5).

use std::collections::HashMap;

use akort_client::StoreSnapshot;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FocusHandle, Focusable as _,
    FontWeight, Global, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, WindowId, div, px,
};

use crate::components;
use crate::favicon_cache::{FaviconCache, favicon_cache_key};
use crate::layout::{LayoutRects, Rect};
use crate::project_icon::{project_wants_favicon, render_project_icon};
use crate::session::{
    AgentAction, DesktopSession, DetailsSubView, ManagementView, OperationalStopKind, PanelTab,
    RoutingTab, operational_stop_kind,
};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::placed;
use crate::views::shortcuts::{chord, shift_chord};

mod account_popover;
mod folder_picker;
mod new_thread;
mod route_picker;
mod toasts;

pub use new_thread::{
    ProjectChoice, available_projects, new_thread_error, selected_new_thread_folders,
    selected_new_thread_project_id, submit_new_thread, toggle_new_thread_folder,
};

pub const PALETTE_W: f32 = 640.0;
pub const PALETTE_MAX_H: f32 = 480.0;
pub const IMPORT_MODAL_W: f32 = 880.0;
pub const IMPORT_MODAL_MAX_H: f32 = 740.0;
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
                .is_some_and(|s| s.needs_focus(slot));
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

pub(crate) fn project_display_name(project_id: &str) -> String {
    let trimmed = project_id
        .trim()
        .strip_prefix("proj-")
        .or_else(|| project_id.trim().strip_prefix("project-"))
        .unwrap_or(project_id.trim());
    if trimmed.is_empty() {
        return "Workspace".to_owned();
    }
    trimmed
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
    crate::views::agent_chat::overlays::is_media_overlay_open_for_window(window_id, cx)
        || (is_main_window
            && window_id.is_some()
            && crate::views::agent_chat::overlays::is_media_overlay_open_for_window(None, cx))
}

pub fn close_lightbox_in_window(
    window_id: Option<WindowId>,
    is_main_window: bool,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    if crate::views::agent_chat::overlays::is_media_overlay_open_for_window(window_id, cx) {
        crate::views::agent_chat::overlays::close_media_overlays_in_window(window_id, window, cx);
    }
    if is_main_window
        && window_id.is_some()
        && crate::views::agent_chat::overlays::is_media_overlay_open_for_window(None, cx)
    {
        crate::views::agent_chat::overlays::close_media_overlays_in_window(None, window, cx);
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
        .rounded(px(5.0))
        .bg(theme::LIP)
        .text_color(theme::BODY)
        .child(label.into())
}

pub(super) fn top_highlight_seam() -> Div {
    div().w_full().h(px(1.0)).flex_none().bg(theme::HIGHLIGHT)
}

fn context_menu_visible_in_window(
    menu: &crate::session::ContextMenuState,
    window_id: Option<WindowId>,
    is_main_window: bool,
) -> bool {
    window_id.map_or(is_main_window, |id| menu.matches_window(id, is_main_window))
}

/// Draws whichever layers are open above every region; an empty element when none are.
pub fn render_overlays(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_overlays_for_window(session, layout, None, true, None, cx)
}

/// Draws open overlay layers, optionally binding `palette_focus` to the command palette search.
pub fn render_overlays_with_focus(
    session: &DesktopSession,
    layout: &LayoutRects,
    palette_focus: Option<&FocusHandle>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_overlays_for_window(session, layout, None, true, palette_focus, cx)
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
    let mut layers = div().absolute().left(px(0.0)).top(px(0.0)).size_full();
    let mut any = false;

    if is_main_window {
        sync_palette_lifecycle(session, cx);
        new_thread::sync_new_thread_lifecycle(session, cx);
        route_picker::sync_route_picker_lifecycle(session, cx);
        crate::views::project_settings::sync_project_settings_lifecycle(session, cx);
        let account_open_gen = sync_account_popover_lifecycle(session, cx);

        if let Some(banner) = session
            .snapshot
            .recovery_banner()
            .filter(|b| b.unresolved_count > 0 && !session.recovery_banner_dismissed)
        {
            any = true;
            layers = layers.child(render_recovery_banner(session, layout, &banner, cx));
        }

        if session.import_modal_open {
            any = true;
            layers = layers
                .child(
                    components::scrim("import-modal-scrim", theme::SCRIM_ALPHA)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            s.close_import_modal(cx);
                        })),
                )
                .child(render_import_modal(session, layout, cx));
        }

        if session.command_palette_open {
            any = true;
            let session_id = cx.entity_id();
            layers = layers
                .child(
                    components::scrim("palette-scrim", theme::SCRIM_ALPHA)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            set_palette_selected_index(session_id, 0, cx);
                            s.toggle_command_palette(cx);
                        })),
                )
                .child(render_command_palette(session, layout, palette_focus, cx));
        }

        if session.route_picker_open {
            any = true;
            layers = layers.child(route_picker::render_route_picker(session, layout, cx));
        }

        if session.new_thread_popover_open {
            any = true;
            layers = layers.child(new_thread::render_new_thread_popover(session, layout, cx));
        }

        if session.account_popover_open {
            any = true;
            layers = layers.child(account_popover::render_account_popover(
                session,
                layout,
                account_open_gen,
                cx,
            ));
        }

        if session.project_settings_project_id.is_some() {
            any = true;
            layers = layers.child(
                crate::views::project_settings::render_project_settings_modal(session, layout, cx),
            );
        }

        if !session.toasts.is_empty() {
            any = true;
            layers = layers.child(toasts::render_toasts(session, layout, cx));
        }

        // Register Lightbox/media overlays whenever Coordinator is not already mounting the same window slot.
        if session.active_management.is_some()
            && let Some(media) =
                crate::views::agent_chat::overlays::render_active_media_overlay_for_window(
                    window_id,
                    layout.type_bump,
                    cx,
                )
        {
            any = true;
            layers = layers.child(media);
        }
        if (window_id.is_some()
            || (session.active_management.is_none() && session.main_window_id.is_some()))
            && let Some(media) =
                crate::views::agent_chat::overlays::render_active_media_overlay_for_window(
                    None,
                    layout.type_bump,
                    cx,
                )
        {
            any = true;
            layers = layers.child(media);
        }
    }

    if let Some(menu) = &session.context_menu
        && context_menu_visible_in_window(menu, window_id, is_main_window)
    {
        any = true;
        layers = layers
            .child(
                placed(layout.window)
                    .id("context-menu-backdrop")
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        if s.context_menu.as_ref().is_some_and(|m| {
                            context_menu_visible_in_window(m, window_id, is_main_window)
                        }) {
                            s.context_menu = None;
                            cx.notify();
                        }
                    })),
            )
            .child(render_context_menu(
                session,
                layout,
                menu,
                window_id,
                is_main_window,
                cx,
            ));
    }

    if any {
        layers.into_any_element()
    } else {
        div().into_any_element()
    }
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

fn outcome_badge(status: Option<i32>) -> (&'static str, theme::Token, theme::Token) {
    match status.and_then(|s| v1::RecoveryOutcomeStatus::try_from(s).ok()) {
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed) => (
            "Resumed",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeStillPaused) => {
            ("Paused", theme::STATUS_WARN, AgentState::NeedsYou.color())
        }
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeFailedRetryable) => {
            ("Needs retry", theme::STATUS_RED, AgentState::Failed.color())
        }
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeSkipped) => {
            ("Skipped", theme::RAISED, theme::MUTED)
        }
        None => ("Paused", theme::STATUS_WARN, theme::RECONNECT),
    }
}

fn render_recovery_banner(
    session: &DesktopSession,
    layout: &LayoutRects,
    banner: &akort_client::RecoveryBanner,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let outcomes: Vec<&v1::RecoveryLeadOutcome> = session
        .snapshot
        .recovery_outcomes
        .iter()
        .filter(|((rid, _), _)| rid == &banner.recovery_id)
        .map(|(_, o)| o)
        .collect();
    let drawer_open = session.recovery_drawer_open;
    let banner_w = 560.0_f32.min((layout.window.w - 24.0).max(320.0));
    let x = (layout.window.w - banner_w - 16.0).max(8.0).round();
    let y = (layout.chrome.bottom() + 8.0).round();
    let headline = format!(
        "Connection restored · {} leads paused",
        banner.unresolved_count
    );

    let mut card = div()
        .flex()
        .flex_col()
        .w(px(banner_w))
        .rounded(px(8.0))
        .bg(theme::WARN)
        .border_1()
        .border_color(theme::RECONNECT.alpha(0.5))
        .shadow_lg()
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(40.0))
                .px(px(12.0))
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(components::icon(
                            theme::RECONNECTING.glyph,
                            14.0,
                            theme::RECONNECT,
                        ))
                        .child(
                            components::text(theme::size::CHROME + bump, theme::INK, headline)
                                .font_weight(FontWeight::MEDIUM)
                                .truncate(),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_none()
                        .gap(px(6.0))
                        .child(
                            components::secondary_button(
                                "recovery-toggle-drawer",
                                if drawer_open { "Hide" } else { "Details" },
                            )
                            .h(px(24.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                |s, _: &ClickEvent, _, cx| {
                                    s.recovery_drawer_open = !s.recovery_drawer_open;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            components::secondary_button("recovery-resume-all", "Resume all")
                                .h(px(24.0))
                                .border_color(theme::RECONNECT)
                                .text_color(theme::RECONNECT)
                                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                    s.recovery_drawer_open = true;
                                    s.resume_all_recovery(cx);
                                })),
                        )
                        .child(
                            components::secondary_button("recovery-dismiss", "Dismiss")
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                    s.recovery_drawer_open = false;
                                    s.dismiss_recovery_banner(cx);
                                })),
                        ),
                ),
        );

    if drawer_open {
        let mut rows: Vec<(String, Option<i32>, String)> = outcomes
            .iter()
            .map(|o| (o.lead_id.clone(), o.status, o.detail.clone()))
            .collect();
        for ((rid, lead_id), entry) in session.snapshot.recovery_leads.iter() {
            if rid == &banner.recovery_id
                && entry.unresolved
                && !rows.iter().any(|(id, _, _)| id == lead_id)
            {
                let status = entry.last_outcome.as_ref().and_then(|o| o.status);
                let detail = entry
                    .last_outcome
                    .as_ref()
                    .map(|o| o.detail.clone())
                    .unwrap_or_else(|| "Paused during disconnect".to_owned());
                rows.push((lead_id.clone(), status, detail));
            }
        }
        let mut drawer = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(8.0))
            .border_t_1()
            .border_color(theme::RECONNECT.alpha(0.25))
            .bg(theme::PANEL);
        if rows.is_empty() {
            drawer = drawer.child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                format!(
                    "{} of {} paused leads awaiting resume.",
                    banner.unresolved_count, banner.total_leads
                ),
            ));
        } else {
            for (lead_id, status, detail) in rows.into_iter().take(6) {
                let (label, fill, color) = outcome_badge(status);
                let name = session
                    .agent(&lead_id)
                    .map_or_else(|| lead_id.clone(), |a| a.title.clone());
                drawer = drawer.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .h(px(24.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    components::mono(
                                        theme::size::MONO_COUNTER + bump,
                                        color,
                                        label,
                                    )
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(fill),
                                )
                                .child(
                                    components::text(
                                        theme::size::CHROME_SMALL + bump,
                                        theme::INK,
                                        name,
                                    )
                                    .truncate(),
                                ),
                        )
                        .child(
                            components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, detail)
                                .truncate(),
                        ),
                );
            }
        }
        drawer = drawer.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .pt(px(4.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!(
                        "batch {} · {} unresolved",
                        banner.recovery_id, banner.unresolved_count
                    ),
                ))
                .child(
                    components::secondary_button("recovery-retry-unresolved", "Retry unresolved")
                        .h(px(24.0))
                        .border_color(theme::RECONNECT)
                        .text_color(theme::RECONNECT)
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.resume_all_recovery(cx);
                        })),
                ),
        );
        card = card.child(drawer);
    }

    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(card)
        .into_any_element()
}

fn render_import_modal(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let rect = import_modal_rect(layout);
    let modal_bg = theme::Token(0x13151B);
    let modal_border = theme::Token(0x282E3D);
    let modal_hairline = theme::Token(0x1B1E28);
    let header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .h(px(42.0))
        .px(px(16.0))
        .bg(modal_bg)
        .border_b_1()
        .border_color(modal_hairline)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("archive", 14.0, theme::Token(0x4B7BF5)))
                .child(
                    components::text(
                        theme::size::CHROME + bump,
                        theme::Token(0xF4F5F8),
                        "Import Workspaces",
                    )
                    .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(overlay_keycap("Esc"))
                .child(
                    div()
                        .id("import-modal-close")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(26.0))
                        .rounded(px(6.0))
                        .hover(|s| s.bg(theme::Token(0x1E222D)))
                        .cursor_pointer()
                        .child(components::icon("x", 14.0, theme::Token(0x9FA7B8)))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            s.close_import_modal(cx);
                        })),
                ),
        );

    let surface = div()
        .key_context("ImportModal")
        .flex()
        .flex_col()
        .size_full()
        .rounded(px(14.0))
        .bg(modal_bg)
        .border_1()
        .border_color(modal_border)
        .shadow_lg()
        .overflow_hidden()
        .child(header)
        .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(
            crate::views::import_wizard::render_import_wizard(session, layout, cx),
        ));

    placed(rect)
        .id("import-modal-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(surface)
        .into_any_element()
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
    OpenRoutingRegistry,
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
                    let count = count_palette_entries(session);
                    move_palette_selection(session_id, -1, count, cx);
                    cx.notify();
                }
                TextInputEvent::Down => {
                    let count = count_palette_entries(session);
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
                    let actions = collect_palette_actions(session);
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

fn thread_latest_timestamp(snapshot: &StoreSnapshot, mission_id: &str) -> (i64, i32, u64) {
    let mut best = (0i64, 0i32);
    let mut consider = |ts: (i64, i32)| {
        if ts > best {
            best = ts;
        }
    };

    if let Some(mission) = snapshot.missions.get(mission_id)
        && let Some(ts) = mission.stale_since.as_ref()
    {
        consider((ts.seconds, ts.nanos));
    }

    let mission_threads: std::collections::HashSet<&str> = snapshot
        .agents
        .iter()
        .filter(|(agent_id, _)| snapshot.agent_mission(agent_id).as_deref() == Some(mission_id))
        .map(|(_, a)| a.thread_id.as_str())
        .collect();

    for item in snapshot.transcript.values() {
        if mission_threads.contains(item.thread_id.as_str())
            && let Some(ts) = item.occurred_at.as_ref()
        {
            consider((ts.seconds, ts.nanos));
        }
    }

    for event in snapshot.route_events.values() {
        if snapshot.agent_mission(&event.agent_id).as_deref() == Some(mission_id)
            && let Some(ts) = event.occurred_at.as_ref()
        {
            consider((ts.seconds, ts.nanos));
        }
    }

    for req in snapshot.requests.values() {
        let source = snapshot.needs_you_source(req);
        if source.mission_id == Some(mission_id)
            && let Some(ts) = req.created_at.as_ref()
        {
            consider((ts.seconds, ts.nanos));
        }
    }

    let rev = snapshot
        .missions
        .get(mission_id)
        .and_then(|m| m.r#ref.as_ref())
        .map_or(0, |r| r.revision);
    (best.0, best.1, rev)
}

fn request_title(req: &v1::OwnerRequest) -> String {
    match req.body.as_ref() {
        Some(v1::owner_request::Body::Decision(d)) => d.question.clone(),
        Some(v1::owner_request::Body::Escalation(e)) => e.question.clone(),
        Some(v1::owner_request::Body::Grant(g)) => {
            if g.reason.is_empty() {
                format!("Grant write access on {}", g.repo_id)
            } else {
                g.reason.clone()
            }
        }
        Some(v1::owner_request::Body::Approval(a)) => a.summary.clone(),
        Some(v1::owner_request::Body::FailedCi(c)) => {
            format!("CI check failed: {}", c.check_name)
        }
        Some(v1::owner_request::Body::ModelApproval(m)) => {
            let binding = m.binding.clone().unwrap_or_default();
            format!(
                "Allow {} ({})",
                binding.selected_model, binding.reasoning_effort
            )
        }
        Some(v1::owner_request::Body::BrowserOrigin(b)) => b.summary.clone(),
        None => "Pending owner request".to_owned(),
    }
}

pub fn build_palette_sections(
    session: &DesktopSession,
) -> (Vec<(String, Vec<PaletteEntry>, bool)>, u64) {
    let (scope, needle) = active_scope(&session.command_palette_query);
    let needle_lower = needle.to_ascii_lowercase();
    let matches_query =
        |text: &str| needle_lower.is_empty() || text.to_ascii_lowercase().contains(&needle_lower);

    let mut active_agents: Vec<&v1::Agent> = session
        .snapshot
        .agents
        .values()
        .filter(|a| {
            matches!(
                DesktopSession::agent_state(a),
                Some(AgentState::Running | AgentState::Waiting | AgentState::NeedsYou)
            )
        })
        .collect();
    active_agents.sort_by(|a, b| {
        let rank = |st: Option<AgentState>| match st {
            Some(AgentState::NeedsYou) => 0u8,
            Some(AgentState::Running) => 1,
            Some(AgentState::Waiting) => 2,
            _ => 3,
        };
        rank(DesktopSession::agent_state(a))
            .cmp(&rank(DesktopSession::agent_state(b)))
            .then_with(|| a.title.cmp(&b.title))
    });

    let project_labels: HashMap<String, String> = session
        .all_projects()
        .into_iter()
        .filter_map(|p| {
            let id = p.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            if id.is_empty() {
                return None;
            }
            let name = if p.name.trim().is_empty() {
                project_display_name(&id)
            } else {
                p.name.trim().to_owned()
            };
            Some((id, name))
        })
        .collect();
    let resolve_project_label = |project_id: &str| -> String {
        project_labels
            .get(project_id)
            .cloned()
            .unwrap_or_else(|| project_display_name(project_id))
    };

    let running_count = session
        .active_mission()
        .and_then(|m| m.counts)
        .map_or(active_agents.len() as u64, |c| c.running);
    let active_project_label = session
        .active_mission()
        .map(|m| resolve_project_label(&m.project_id))
        .unwrap_or_else(|| "Workspace".to_owned());
    let thread_breadcrumb = session.active_mission().map_or_else(
        || active_project_label.clone(),
        |m| format!("{active_project_label} · {}", m.title),
    );

    let mut sections: Vec<(String, Vec<PaletteEntry>, bool)> = Vec::new();
    let mut seen_actions: Vec<PaletteAction> = Vec::new();

    if scope.is_none() || scope == Some("t:") {
        let mut threads: Vec<(&String, &v1::Mission, (i64, i32, u64))> = session
            .snapshot
            .missions
            .iter()
            .filter(|(_, m)| !m.archived)
            .map(|(id, m)| (id, m, thread_latest_timestamp(&session.snapshot, id)))
            .collect();
        threads.sort_by(|(a_id, a_m, a_ts), (b_id, b_m, b_ts)| {
            b_ts.cmp(a_ts)
                .then_with(|| {
                    (b_id.as_str() == session.active_mission_id)
                        .cmp(&(a_id.as_str() == session.active_mission_id))
                })
                .then_with(|| a_m.title.cmp(&b_m.title))
                .then_with(|| a_id.cmp(b_id))
        });

        let mut thread_entries = Vec::new();
        for (id, thread, _) in threads
            .into_iter()
            .filter(|(_, t, _)| {
                matches_query(&t.title) || matches_query(&resolve_project_label(&t.project_id))
            })
            .take(if scope == Some("t:") { 6 } else { 2 })
        {
            let proj = resolve_project_label(&thread.project_id);
            let action = PaletteAction::SelectThread(id.clone());
            seen_actions.push(action.clone());
            thread_entries.push(PaletteEntry {
                id: format!("palette-thread-{id}"),
                icon: "layers",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: thread.title.clone(),
                status: None,
                shortcut: None,
                metric: "Thread".to_owned(),
                breadcrumb: format!("{proj} · {}", thread.title),
                action,
            });
        }
        if !thread_entries.is_empty() {
            let label = if scope == Some("t:") {
                "THREADS".to_owned()
            } else {
                "RECENT".to_owned()
            };
            sections.push((label, thread_entries, false));
        }
    }

    if scope.is_none() {
        let mut needs_entries = Vec::new();
        for req in session.snapshot.open_requests().into_iter().take(6) {
            let title = request_title(req);
            let source = session.snapshot.needs_you_source(req);
            let agent_name = source.agent_title.unwrap_or("Agent");
            let thread_name = source.mission_title.unwrap_or("Thread");
            if !matches_query(&title) && !matches_query(agent_name) && !matches_query("needs you") {
                continue;
            }
            let req_id = req
                .r#ref
                .as_ref()
                .map_or_else(|| req.source_id.clone(), |r| r.id.clone());
            needs_entries.push(PaletteEntry {
                id: format!("palette-needs-{req_id}"),
                icon: "inbox",
                icon_color: AgentState::NeedsYou.color(),
                project_icon: None,
                title,
                status: Some(AgentState::NeedsYou),
                shortcut: None,
                metric: if req.blocking {
                    "Blocking".to_owned()
                } else {
                    "Needs you".to_owned()
                },
                breadcrumb: format!("{thread_name} · {agent_name}"),
                action: PaletteAction::OpenNeedsYou,
            });
            if needs_entries.len() >= 2 {
                break;
            }
        }
        if !needs_entries.is_empty() {
            sections.push(("NEEDS YOU".to_owned(), needs_entries, false));
        }
    }

    if scope.is_none() || scope == Some("@") {
        let mut agent_entries = Vec::new();
        for agent in active_agents
            .iter()
            .copied()
            .filter(|a| matches_query(&a.title) || matches_query(&a.role_key))
            .take(if scope == Some("@") { 6 } else { 2 })
        {
            let id = agent
                .r#ref
                .as_ref()
                .map_or_else(|| agent.title.clone(), |r| r.id.clone());
            let state = DesktopSession::agent_state(agent).unwrap_or(AgentState::Running);
            let role_label = capitalize_role(&agent.role_key);
            let parent_crumb = agent
                .parent_id
                .as_deref()
                .and_then(|pid| session.agent(pid))
                .map(|p| format!("{} · {role_label}", p.title))
                .unwrap_or_else(|| format!("{thread_breadcrumb} · {role_label}"));
            let action = PaletteAction::OpenAgentInline(id.clone());
            seen_actions.push(action.clone());
            agent_entries.push(PaletteEntry {
                id: format!("palette-agent-{id}"),
                icon: theme::role_icon_name(&agent.role_key),
                icon_color: theme::BODY,
                project_icon: None,
                title: agent.title.clone(),
                status: Some(state),
                shortcut: None,
                metric: role_label,
                breadcrumb: parent_crumb,
                action,
            });
        }
        if !agent_entries.is_empty() {
            sections.push((
                format!("ACTIVE AGENTS · {running_count}"),
                agent_entries,
                true,
            ));
        }
    }

    if scope.is_none() || scope == Some("#") {
        let mut prs: Vec<(&String, &v1::PullRequest)> = session.snapshot.prs.iter().collect();
        prs.sort_by(|(_, a), (_, b)| {
            (b.unresolved_count > 0)
                .cmp(&(a.unresolved_count > 0))
                .then_with(|| b.watched.cmp(&a.watched))
                .then_with(|| b.number.cmp(&a.number))
        });
        let mut pr_entries = Vec::new();
        for (id, pr) in prs {
            let label = format!("#{} {}", pr.number, pr.branch);
            if !matches_query(&label) && !matches_query(&pr.repo_id) && !matches_query("pr") {
                continue;
            }
            let action = PaletteAction::OpenPr(id.clone());
            seen_actions.push(action.clone());
            pr_entries.push(PaletteEntry {
                id: format!("palette-pr-{id}"),
                icon: "git-pull-request",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: label,
                status: None,
                shortcut: None,
                metric: pr.head_sha.clone(),
                breadcrumb: format!("{} · Pull request", pr.repo_id),
                action,
            });
            if pr_entries.len() >= if scope == Some("#") { 6 } else { 2 } {
                break;
            }
        }
        if !pr_entries.is_empty() || scope == Some("#") {
            sections.push(("PRS".to_owned(), pr_entries, false));
        }
    }

    if scope == Some("~") {
        let mut harness_entries = Vec::new();
        for (id, account) in session.snapshot.accounts.iter().take(6) {
            let label = format!("{} · {}", account.harness_key, account.label);
            if !matches_query(&label) {
                continue;
            }
            let pins = session.snapshot.pins_on(id);
            harness_entries.push(PaletteEntry {
                id: format!("palette-harness-{id}"),
                icon: "cpu",
                icon_color: theme::MUTED,
                project_icon: None,
                title: label,
                status: None,
                shortcut: None,
                metric: format!("{pins} pins"),
                breadcrumb: "Routing & Accounts".to_owned(),
                action: PaletteAction::OpenRoutingRegistry,
            });
        }
        sections.push(("HARNESSES".to_owned(), harness_entries, false));
    }

    if scope.is_none() && !needle_lower.is_empty() {
        let mut matched_projects: Vec<(bool, String, String, u64, v1::Project)> = session
            .all_projects()
            .into_iter()
            .filter_map(|project| {
                let r = project.r#ref.as_ref()?;
                let pid = r.id.trim().to_owned();
                if pid.is_empty() {
                    return None;
                }
                let title = if project.name.trim().is_empty() {
                    project_display_name(&pid)
                } else {
                    project.name.trim().to_owned()
                };
                if !matches_query(&title) && !matches_query(&pid) {
                    return None;
                }
                let archived = project.settings.as_ref().is_some_and(|s| s.archived);
                Some((archived, title, pid, r.revision, project))
            })
            .collect();
        matched_projects.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let mut proj_entries = Vec::new();
        for (archived, title, pid, revision, project) in matched_projects {
            let first_thread = session
                .snapshot
                .missions
                .iter()
                .find(|(_, m)| !m.archived && m.project_id == pid)
                .map(|(id, _)| id.clone());
            let action = if archived {
                PaletteAction::OpenProjectSettings(pid.clone())
            } else {
                first_thread
                    .map(PaletteAction::SelectThread)
                    .unwrap_or_else(|| PaletteAction::OpenNewThreadForProject(pid.clone()))
            };
            if seen_actions.contains(&action) {
                continue;
            }
            seen_actions.push(action.clone());
            proj_entries.push(PaletteEntry {
                id: format!("palette-project-{pid}"),
                icon: "folder",
                icon_color: theme::ACCENT,
                project_icon: Some(PaletteProjectIcon {
                    id: pid.clone(),
                    name: title.clone(),
                    settings: project.settings.clone(),
                    revision,
                }),
                title,
                status: None,
                shortcut: None,
                metric: if archived {
                    "Archived".to_owned()
                } else {
                    "Project".to_owned()
                },
                breadcrumb: if archived {
                    format!("{pid} · Archived")
                } else {
                    pid
                },
                action,
            });
            if proj_entries.len() >= 4 {
                break;
            }
        }
        if !proj_entries.is_empty() {
            sections.push(("PROJECTS".to_owned(), proj_entries, false));
        }

        let mut sched_tasks: Vec<&v1::ScheduledTask> =
            session.snapshot.scheduled_tasks.values().collect();
        sched_tasks.sort_by_key(|t| (!t.enabled, t.title.to_lowercase(), t.id.clone()));
        let mut sched_entries = Vec::new();
        for task in sched_tasks {
            let summary = crate::views::schedules::format_trigger_summary(task.trigger.as_ref());
            if !matches_query(&task.title)
                && !matches_query(&task.prompt)
                && !matches_query(&summary)
            {
                continue;
            }
            let action = PaletteAction::SelectSchedule(task.id.clone());
            if seen_actions.contains(&action) {
                continue;
            }
            seen_actions.push(action.clone());
            let status_label = crate::views::schedules::schedule_status(task).spec().0;
            sched_entries.push(PaletteEntry {
                id: format!("palette-schedule-{}", task.id),
                icon: "clock",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: task.title.clone(),
                status: None,
                shortcut: None,
                metric: status_label.to_owned(),
                breadcrumb: summary,
                action,
            });
            if sched_entries.len() >= 4 {
                break;
            }
        }
        if !sched_entries.is_empty() {
            sections.push(("SCHEDULES".to_owned(), sched_entries, false));
        }
    }

    if scope.is_none() || scope == Some("d:") {
        let mut doc_entries = Vec::new();
        for (idx, hit) in session.palette_doc_hits.iter().take(6).enumerate() {
            let title = if hit.heading.trim().is_empty() {
                hit.rel_path.clone()
            } else {
                format!("{} · {}", hit.heading, hit.rel_path)
            };
            let breadcrumb = if hit.snippet.trim().is_empty() {
                hit.rel_path.clone()
            } else {
                hit.snippet.trim().to_owned()
            };
            doc_entries.push(PaletteEntry {
                id: format!("palette-doc-{idx}-{}-{}", hit.doc_id, hit.heading),
                icon: "file-text",
                icon_color: theme::ACCENT,
                project_icon: None,
                title,
                status: None,
                shortcut: None,
                metric: "Doc".to_owned(),
                breadcrumb,
                action: PaletteAction::OpenDocs,
            });
        }
        if scope == Some("d:") && doc_entries.is_empty() {
            doc_entries.push(PaletteEntry {
                id: "palette-doc-open".to_owned(),
                icon: "file-text",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Open Docs".to_owned(),
                status: None,
                shortcut: Some(shift_chord("D")),
                metric: "Docs".to_owned(),
                breadcrumb: "Subsystem docs and review guides".to_owned(),
                action: PaletteAction::OpenDocs,
            });
        }
        if !doc_entries.is_empty() {
            sections.push(("DOCS".to_owned(), doc_entries, false));
        }
    }

    if !needle_lower.is_empty() && scope != Some("d:") {
        let mut search_entries = Vec::new();
        for hit in &session.palette_search_hits {
            if let Some(entry) = palette_entry_from_search_hit(hit, &seen_actions) {
                seen_actions.push(entry.action.clone());
                search_entries.push(entry);
                if search_entries.len() >= 6 {
                    break;
                }
            }
        }
        if !search_entries.is_empty() {
            sections.push(("SEARCH".to_owned(), search_entries, false));
        }
    }

    if scope.is_none() || scope == Some(">") {
        let pause_label = if session.is_paused() {
            "Resume thread"
        } else {
            "Pause thread"
        };
        let mut cmd_entries = Vec::new();
        if matches_query("New thread") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-new-thread".to_owned(),
                icon: "plus",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "New thread".to_owned(),
                status: None,
                shortcut: Some(chord("N")),
                metric: "Thread".to_owned(),
                breadcrumb: "Start a new thread in a worktree or branch".to_owned(),
                action: PaletteAction::OpenNewThread,
            });
        }
        if matches_query("New project") || matches_query("create project") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-new-project".to_owned(),
                icon: "folder",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "New project".to_owned(),
                status: None,
                shortcut: None,
                metric: "Project".to_owned(),
                breadcrumb: "Bind a local repository or workspace".to_owned(),
                action: PaletteAction::OpenCreateProject,
            });
        }
        if matches_query("Docs") || matches_query("documentation") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-docs".to_owned(),
                icon: "file-text",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Docs".to_owned(),
                status: None,
                shortcut: Some(shift_chord("D")),
                metric: "Docs".to_owned(),
                breadcrumb: "Subsystem map and review guides".to_owned(),
                action: PaletteAction::OpenDocs,
            });
        }
        if matches_query("Open Schedules")
            || matches_query("schedules")
            || matches_query("cron")
            || matches_query("timer")
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-open-schedules".to_owned(),
                icon: "clock",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Open Schedules".to_owned(),
                status: None,
                shortcut: Some(shift_chord("S")),
                metric: "Schedules".to_owned(),
                breadcrumb: "View and manage recurring and one-shot tasks".to_owned(),
                action: PaletteAction::OpenSchedules,
            });
        }
        if matches_query("New Schedule")
            || matches_query("create schedule")
            || matches_query("schedule task")
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-new-schedule".to_owned(),
                icon: "clock",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "New Schedule".to_owned(),
                status: None,
                shortcut: None,
                metric: "Schedules".to_owned(),
                breadcrumb: "Create a recurring or one-shot scheduled task".to_owned(),
                action: PaletteAction::NewSchedule,
            });
        }
        if matches_query("Import existing work") || matches_query("import wizard") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-import".to_owned(),
                icon: "archive",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Import existing work".to_owned(),
                status: None,
                shortcut: Some(shift_chord("I")),
                metric: "Import".to_owned(),
                breadcrumb: "Preview, stage, and commit imported sessions".to_owned(),
                action: PaletteAction::OpenImportModal,
            });
        }
        if matches_query("Design Inspector") || matches_query("design gate") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-design-inspector".to_owned(),
                icon: "drafting-compass",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Design Inspector".to_owned(),
                status: None,
                shortcut: Some(shift_chord("E")),
                metric: "Design".to_owned(),
                breadcrumb: "Inspect artifacts, layers, and design gates".to_owned(),
                action: PaletteAction::OpenDesignInspector,
            });
        }
        if matches_query("Switch model / hand off") || matches_query("route picker") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-switch-model".to_owned(),
                icon: "arrow-left-right",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Switch model / hand off".to_owned(),
                status: None,
                shortcut: Some(chord("M")),
                metric: "Handoff".to_owned(),
                breadcrumb: "Context handoff · Switch model, harness, or account".to_owned(),
                action: PaletteAction::OpenRoutePicker,
            });
        }
        if matches_query(pause_label) || matches_query("pause tree") || matches_query("resume tree")
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-pause-tree".to_owned(),
                icon: if session.is_paused() { "play" } else { "pause" },
                icon_color: theme::MUTED,
                project_icon: None,
                title: pause_label.to_owned(),
                status: None,
                shortcut: Some(shift_chord("P")),
                metric: "Thread".to_owned(),
                breadcrumb: thread_breadcrumb.clone(),
                action: PaletteAction::TogglePauseTree,
            });
        }
        if session.active_mission().is_some()
            && (matches_query("Regenerate title") || matches_query("auto title"))
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-regenerate-title".to_owned(),
                icon: "rotate-cw",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Regenerate title".to_owned(),
                status: None,
                shortcut: None,
                metric: "Thread".to_owned(),
                breadcrumb: format!("{thread_breadcrumb} · Auto-generate title"),
                action: PaletteAction::RegenerateMissionTitle,
            });
        }
        if active_context_thread_id(session).is_some()
            && (matches_query("Clear context")
                || matches_query("/clear")
                || matches_query("fresh session"))
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-clear-context".to_owned(),
                icon: "rotate-ccw",
                icon_color: theme::MUTED,
                project_icon: None,
                title: "Clear context".to_owned(),
                status: None,
                shortcut: None,
                metric: "Thread".to_owned(),
                breadcrumb: akort_proto::CONTEXT_CLEARED_MARKER_LABEL.to_owned(),
                action: PaletteAction::ClearContext,
            });
        }
        if !cmd_entries.is_empty() || scope == Some(">") {
            sections.push(("COMMANDS".to_owned(), cmd_entries, false));
        }
    }

    (sections, running_count)
}

fn palette_entry_from_search_hit(
    hit: &v1::SearchHit,
    seen_actions: &[PaletteAction],
) -> Option<PaletteEntry> {
    let kind = hit
        .kind
        .and_then(|raw| v1::SearchKind::try_from(raw).ok())?;
    let ref_id = hit.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
    let (icon, icon_color, metric, action) = match kind {
        v1::SearchKind::Mission => (
            "layers",
            theme::ACCENT,
            "Thread",
            PaletteAction::SelectThread(ref_id.clone()),
        ),
        v1::SearchKind::Agent => (
            hit.role_key.as_deref().map_or("cpu", theme::role_icon_name),
            theme::BODY,
            "Agent",
            PaletteAction::OpenAgentInline(ref_id.clone()),
        ),
        v1::SearchKind::Pr => (
            "git-pull-request",
            theme::ACCENT,
            "PR",
            PaletteAction::OpenPr(ref_id.clone()),
        ),
        v1::SearchKind::Request => (
            "inbox",
            AgentState::NeedsYou.color(),
            "Needs you",
            PaletteAction::OpenNeedsYou,
        ),
        v1::SearchKind::Setting => (
            "settings",
            theme::MUTED,
            "Settings",
            PaletteAction::OpenSettings,
        ),
        v1::SearchKind::Stage => (
            "list-checks",
            theme::MUTED,
            "Stage",
            PaletteAction::OpenDetailsStages,
        ),
        v1::SearchKind::Harness
        | v1::SearchKind::Model
        | v1::SearchKind::Pool
        | v1::SearchKind::Account => (
            "cpu",
            theme::MUTED,
            "Route",
            PaletteAction::OpenRoutingRegistry,
        ),
        v1::SearchKind::Command => {
            let action = match ref_id.as_str() {
                "cmd-pause-tree" | "cmd-resume-tree" => PaletteAction::TogglePauseTree,
                "cmd-open-pr" => PaletteAction::OpenPr(String::new()),
                _ => return None,
            };
            ("zap", theme::MUTED, "Command", action)
        }
    };
    if seen_actions.contains(&action) {
        return None;
    }
    let state = AgentState::from_wire(hit.state);
    let title = hit
        .label
        .replace("mission", "thread")
        .replace("Mission", "Thread");
    let breadcrumb = if hit.breadcrumb.trim().is_empty() {
        metric.to_owned()
    } else {
        hit.breadcrumb
            .replace("mission", "thread")
            .replace("Mission", "Thread")
    };
    Some(PaletteEntry {
        id: format!("palette-search-{}-{ref_id}", kind as i32),
        icon,
        icon_color,
        project_icon: None,
        title,
        status: state,
        shortcut: hit.shortcut_key.clone().map(SharedString::from),
        metric: metric.to_owned(),
        breadcrumb,
        action,
    })
}

fn collect_palette_actions(session: &DesktopSession) -> Vec<PaletteAction> {
    let (sections, _) = build_palette_sections(session);
    sections
        .into_iter()
        .flat_map(|(_, items, _)| items.into_iter().map(|entry| entry.action))
        .collect()
}

fn count_palette_entries(session: &DesktopSession) -> usize {
    let (sections, _) = build_palette_sections(session);
    sections.iter().map(|(_, items, _)| items.len()).sum()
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
                session.active_management = None;
                session.active_tab = PanelTab::Tree;
                cx.notify();
            }
        }
        PaletteAction::OpenPr(pr_id) => {
            if !pr_id.is_empty() {
                session.selected_pr_id = pr_id;
            }
            session.active_management = None;
            session.active_tab = PanelTab::Prs;
            cx.notify();
        }
        PaletteAction::OpenNeedsYou => {
            session.set_tab(PanelTab::NeedsYou, cx);
        }
        PaletteAction::OpenRoutingRegistry => {
            session.open_management(Some(ManagementView::Routing(RoutingTab::Registry)), cx);
        }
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
            crate::views::onboarding::open_create_project_flow(session, cx);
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
            crate::views::details::open_design_inspector(session, None, cx);
        }
        PaletteAction::OpenSettings => {
            session.open_management(None, cx);
            session.set_settings_open(true, cx);
        }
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

fn render_command_palette(
    session: &DesktopSession,
    layout: &LayoutRects,
    palette_focus: Option<&FocusHandle>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let rect = palette_rect(layout);
    let session_id = cx.entity_id();
    let input = palette_input(cx);
    let input_focus = input.focus_handle(cx);
    let (scope, _) = active_scope(&session.command_palette_query);

    let (sections, running_count) = build_palette_sections(session);
    let key_actions: Vec<PaletteAction> = sections
        .iter()
        .flat_map(|(_, items, _)| items.iter().map(|entry| entry.action.clone()))
        .collect();
    let visible_count = key_actions.len();
    let selected_idx = if visible_count == 0 {
        0
    } else {
        palette_selected_index(session_id, cx).min(visible_count - 1)
    };
    set_palette_selected_index(session_id, selected_idx, cx);

    let focus_for_click = input_focus.clone();
    let search_bar = div()
        .id("palette-search-input")
        .w_full()
        .flex_none()
        .h(px(40.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_2()
        .border_color(theme::FOCUS)
        .cursor_text()
        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
            window.focus(&focus_for_click, cx);
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .flex_1()
                .min_w_0()
                .child(components::icon("search", 14.0, theme::MUTED))
                .child(div().flex_1().min_w_0().child(input.clone())),
        )
        .child(
            overlay_keycap("Esc")
                .id("palette-esc")
                .cursor_pointer()
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    set_palette_selected_index(session_id, 0, cx);
                    s.toggle_command_palette(cx);
                })),
        );

    let chips_row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .pt(px(8.0))
        .pb(px(6.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .children(SCOPE_CHIPS.into_iter().map(|(prefix, label)| {
                    let selected = scope == Some(prefix);
                    let chip_input = input.clone();
                    components::pill_chip(label, selected)
                        .id(SharedString::from(format!("palette-scope-{prefix}")))
                        .cursor_pointer()
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            if active_scope(&s.command_palette_query).0 == Some(prefix) {
                                s.command_palette_query.clear();
                            } else {
                                s.command_palette_query = format!("{prefix} ");
                            }
                            let next = s.command_palette_query.clone();
                            chip_input.update(cx, |i, cx| i.sync_external(&next, cx));
                            set_palette_selected_index(session_id, 0, cx);
                            s.schedule_palette_search(cx);
                            cx.notify();
                        }))
                })),
        )
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            "Tab cycles scope",
        ));

    let mut list = div()
        .id("palette-results-scroll")
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .py(px(4.0))
        .overflow_y_scroll();

    let mut flat_idx = 0usize;
    for (section_idx, (label, entries, show_all_agents)) in sections.into_iter().enumerate() {
        let mut header = components::section_label(label).px(px(8.0)).pb(px(4.0));
        header = if section_idx == 0 {
            header.pt(px(4.0))
        } else {
            header.pt(px(6.0))
        };
        list = list.child(header);
        for entry in entries {
            let is_active = flat_idx == selected_idx;
            flat_idx += 1;
            let action = entry.action;
            let leading_icon = if let Some(picon) = entry.project_icon {
                let cached = if project_wants_favicon(picon.settings.as_ref()) {
                    let path = picon
                        .settings
                        .as_ref()
                        .map_or("", |s| s.favicon_path.as_str());
                    let key = favicon_cache_key(picon.revision, path);
                    FaviconCache::ensure_loaded(&picon.id, &key, session, cx)
                } else {
                    None
                };
                render_project_icon(&picon.name, picon.settings.as_ref(), cached, 24.0)
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .bg(theme::TILE)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(components::icon(entry.icon, 14.0, entry.icon_color))
                    .into_any_element()
            };
            list = list.child(
                palette_row(
                    entry.id,
                    leading_icon,
                    entry.title,
                    entry.status,
                    entry.shortcut,
                    entry.metric,
                    entry.breadcrumb,
                    is_active,
                    bump,
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    activate_palette_action(s, action.clone(), cx);
                })),
            );
        }
        if show_all_agents {
            list = list.child(
                div()
                    .id("palette-show-all-agents")
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::HIGHLIGHT))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::ACCENT,
                        format!("Show all {running_count} agents"),
                    ))
                    .child(components::icon("arrow-right", 12.0, theme::ACCENT))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.active_management = None;
                        s.active_tab = PanelTab::Tree;
                        s.command_palette_open = false;
                        s.command_palette_query.clear();
                        set_palette_selected_index(session_id, 0, cx);
                        cx.notify();
                    })),
            );
        }
    }

    let footer = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .h(px(34.0))
        .px(px(12.0))
        .bg(theme::PALETTE)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(footer_hint("↑↓", "Navigate", bump))
                .child(footer_hint("↵", "Open", bump))
                .child(footer_hint("Tab", "Scope", bump))
                .child(footer_hint("Esc", "Close", bump)),
        )
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            if session.palette_search_loading {
                format!("Searching… · {visible_count} shown")
            } else {
                format!("{visible_count} shown")
            },
        ));

    let mut surface = components::l6_surface()
        .key_context("PaletteSearch")
        .flex()
        .flex_col()
        .size_full()
        .overflow_hidden();
    if let Some(focus) = palette_focus {
        surface = surface.track_focus(focus);
    }
    let key_input = input.clone();
    // Handle keys on the outer palette focus handle too so RootView's palette_focus works seamlessly before clicking TextInput.
    surface = surface
        .on_key_down(cx.listener(move |s, event: &KeyDownEvent, window, cx| {
            if key_input.read(cx).is_focused(window) {
                return;
            }
            let ks = &event.keystroke;
            if ks.key == "escape" || ks.modifiers.control || ks.modifiers.platform {
                return;
            }
            match ks.key.as_str() {
                "up" => {
                    move_palette_selection(session_id, -1, key_actions.len(), cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                "down" => {
                    move_palette_selection(session_id, 1, key_actions.len(), cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                "enter" => {
                    if !key_actions.is_empty() {
                        let idx = palette_selected_index(session_id, cx).min(key_actions.len() - 1);
                        let action = key_actions[idx].clone();
                        activate_palette_action(s, action, cx);
                    }
                    cx.stop_propagation();
                }
                "backspace" => {
                    s.command_palette_query.pop();
                    let next = s.command_palette_query.clone();
                    key_input.update(cx, |i, cx| i.sync_external(&next, cx));
                    set_palette_selected_index(session_id, 0, cx);
                    s.schedule_palette_search(cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                "tab" => {
                    cycle_palette_scope(&mut s.command_palette_query, ks.modifiers.shift);
                    let next = s.command_palette_query.clone();
                    key_input.update(cx, |i, cx| i.sync_external(&next, cx));
                    set_palette_selected_index(session_id, 0, cx);
                    s.schedule_palette_search(cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {
                    if !ks.modifiers.alt
                        && let Some(ch) = ks.key_char.as_deref()
                        && !ch.is_empty()
                        && !ch.chars().any(char::is_control)
                    {
                        s.command_palette_query.push_str(ch);
                        let next = s.command_palette_query.clone();
                        key_input.update(cx, |i, cx| i.sync_external(&next, cx));
                        set_palette_selected_index(session_id, 0, cx);
                        s.schedule_palette_search(cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                }
            }
        }))
        .child(top_highlight_seam())
        .child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .px(px(10.0))
                .pt(px(10.0))
                .overflow_hidden()
                .child(search_bar)
                .child(chips_row)
                .child(components::hairline_h())
                .child(list),
        )
        .child(footer);

    // Keep occlusion on the outer positioned wrapper so `surface`'s `track_focus` mouse-down still runs first.
    placed(rect)
        .id("command-palette-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(surface)
        .into_any_element()
}

fn capitalize_role(role: &str) -> String {
    let mut chars = role.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => "Agent".to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn palette_row(
    id: impl Into<gpui::ElementId>,
    leading_icon: AnyElement,
    title: impl Into<SharedString>,
    status: Option<AgentState>,
    shortcut: Option<SharedString>,
    metric: impl Into<SharedString>,
    breadcrumb: impl Into<SharedString>,
    active: bool,
    bump: f32,
) -> gpui::Stateful<Div> {
    let metric_str: SharedString = metric.into();
    let right = if let Some(key) = shortcut {
        overlay_keycap(key).into_any_element()
    } else if let Some(state) = status {
        components::status_badge(state).into_any_element()
    } else if metric_str.as_ref() == "Archived" {
        div()
            .flex_none()
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(5.0))
            .bg(theme::RAISED)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                metric_str,
            ))
            .into_any_element()
    } else {
        components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, metric_str)
            .flex_none()
            .into_any_element()
    };
    let mut row = div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .h(px(42.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::HIGHLIGHT))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .flex_1()
                .min_w_0()
                .child(leading_icon)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .flex_1()
                        .child(components::title(theme::size::NODE_TITLE + bump, title).truncate())
                        .child(
                            components::metadata(theme::size::TRAY_LABEL + bump, breadcrumb)
                                .truncate(),
                        ),
                ),
        )
        .child(right);
    if active {
        row = row.bg(theme::HIGHLIGHT);
    }
    row
}

pub(super) fn footer_hint(key: &'static str, label: &'static str, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .child(overlay_keycap(key))
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::MUTED,
            label,
        ))
}

fn step_context_menu_index(current: usize, delta: isize, len: usize) -> usize {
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

/// Handles Up/Down/Enter for an open main-window context menu; returns `false` for all other keys.
pub fn handle_context_menu_key(
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) -> bool {
    handle_context_menu_key_for_window(session, event, true, window, cx)
}

/// Handles Up/Down/Enter only when the open context menu belongs to `window`.
pub fn handle_context_menu_key_for_window(
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    is_main_window: bool,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) -> bool {
    if !session
        .context_menu
        .as_ref()
        .is_some_and(|m| m.matches_window(window.window_handle().window_id(), is_main_window))
    {
        return false;
    }
    let ks = &event.keystroke;
    if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
        return false;
    }
    let count = AgentAction::ALL.len();
    match ks.key.as_str() {
        "up" => {
            if let Some(menu) = &mut session.context_menu {
                menu.selected_index = step_context_menu_index(menu.selected_index, -1, count);
            }
            cx.notify();
            true
        }
        "down" => {
            if let Some(menu) = &mut session.context_menu {
                menu.selected_index = step_context_menu_index(menu.selected_index, 1, count);
            }
            cx.notify();
            true
        }
        "enter" => {
            let Some(menu) = session.context_menu.take() else {
                return false;
            };
            let selected = menu.selected_index.min(count - 1);
            let action = AgentAction::ALL[selected];
            let target = menu
                .target
                .or_else(|| session.resolve_agent_target(&menu.agent_id));
            if let Some(target) = target {
                session.dispatch_agent_action(target, action, window, cx);
            } else {
                cx.notify();
            }
            true
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContextMenuItemSpec {
    action: AgentAction,
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    shortcut: Option<&'static str>,
    destructive: bool,
}

fn context_menu_specs(
    is_pinned: bool,
    can_pin: bool,
    stop_kind: OperationalStopKind,
    watcher_paused: bool,
    selected_index: usize,
) -> Vec<ContextMenuItemSpec> {
    let selected = selected_index.min(AgentAction::ALL.len() - 1);
    AgentAction::ALL
        .into_iter()
        .enumerate()
        .map(|(idx, action)| {
            let (id, icon, label, destructive) = match action {
                AgentAction::OpenInline => {
                    ("ctx-open-inline", "message-square", action.label(), false)
                }
                AgentAction::PopOutWindow => {
                    ("ctx-pop-out", "external-link", action.label(), false)
                }
                AgentAction::PinToGrid => (
                    "ctx-pin-grid",
                    "pin",
                    if is_pinned {
                        "Unpin from Grid"
                    } else {
                        action.label()
                    },
                    false,
                ),
                AgentAction::SteerNow => ("ctx-steer-now", "zap", action.label(), false),
                AgentAction::SwitchModel => (
                    "ctx-switch-model",
                    "arrow-left-right",
                    action.label(),
                    false,
                ),
                AgentAction::FocusSubtree => ("ctx-focus-subtree", "focus", action.label(), false),
                AgentAction::ViewDetailsAndLogs => ("ctx-view-logs", "logs", action.label(), false),
                AgentAction::CopyThreadLink => ("ctx-copy-link", "link", action.label(), false),
                AgentAction::RestartFresh => ("ctx-restart", "rotate-ccw", action.label(), true),
                AgentAction::StopAgentOrSubtree => {
                    let (icon, label, destructive) = match stop_kind {
                        OperationalStopKind::Watcher if watcher_paused => {
                            ("play", "Resume watcher", false)
                        }
                        OperationalStopKind::Watcher => ("pause", "Pause watcher", true),
                        OperationalStopKind::Subtree => ("square", "Stop subtree", true),
                        OperationalStopKind::SingleAgent => ("square", "Stop agent", true),
                    };
                    ("ctx-stop-agent", icon, label, destructive)
                }
            };
            let shortcut = if action == AgentAction::PinToGrid && !is_pinned && !can_pin {
                Some("4/4")
            } else if idx == selected {
                Some("↵")
            } else {
                None
            };
            ContextMenuItemSpec {
                action,
                id,
                icon,
                label,
                shortcut,
                destructive,
            }
        })
        .collect()
}

fn menu_item(spec: &ContextMenuItemSpec, focused: bool, bump: f32) -> gpui::Stateful<Div> {
    let text_color = if spec.destructive {
        theme::DANGER
    } else if focused {
        theme::INK
    } else {
        theme::BODY
    };
    let icon_color = if spec.destructive {
        theme::DANGER
    } else if focused {
        theme::INK
    } else {
        theme::MUTED
    };
    let hover_bg = if spec.destructive {
        theme::STATUS_RED.alpha(0.65)
    } else {
        theme::HIGHLIGHT.hsla()
    };
    let mut row = div()
        .id(spec.id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(spec.icon, 14.0, icon_color))
                .child(
                    components::text(theme::size::NODE_TITLE + bump, text_color, spec.label)
                        .font_weight(FontWeight::MEDIUM),
                ),
        );
    if focused {
        row = row.bg(if spec.destructive {
            theme::STATUS_RED.alpha(0.65)
        } else {
            theme::RAISED.hsla()
        });
    }
    if let Some(key) = spec.shortcut {
        row = row.child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                if spec.destructive {
                    theme::DANGER
                } else {
                    theme::MUTED
                },
                key,
            )
            .font_weight(FontWeight::MEDIUM),
        );
    }
    row
}

fn menu_divider() -> Div {
    div().py(px(4.0)).child(
        div()
            .w_full()
            .h(px(1.0))
            .flex_none()
            .bg(theme::hairline_rgba()),
    )
}

fn render_context_menu(
    session: &DesktopSession,
    layout: &LayoutRects,
    menu: &crate::session::ContextMenuState,
    window_id: Option<WindowId>,
    is_main_window: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let rect = menu_rect(layout, menu.position, MENU_H);
    let target_agent_id = menu
        .target
        .as_ref()
        .map_or(menu.agent_id.as_str(), |t| t.agent_id.as_str());
    let is_pinned = session.is_pinned_to_grid(target_agent_id);
    let can_pin = session.can_pin_to_grid();
    let stop_kind = operational_stop_kind(session.agent(target_agent_id));
    let watcher_paused = session.is_watcher_agent_paused(target_agent_id);
    let selected_index = menu.selected_index.min(AgentAction::ALL.len() - 1);
    let specs = context_menu_specs(
        is_pinned,
        can_pin,
        stop_kind,
        watcher_paused,
        selected_index,
    );

    let mut content = div().flex().flex_col().p(px(6.0));
    let mut emitted_destructive_divider = false;

    for (idx, spec) in specs.iter().enumerate() {
        if spec.action.is_destructive() && !emitted_destructive_divider {
            emitted_destructive_divider = true;
            content = content.child(menu_divider());
        }
        let action = spec.action;
        let menu_target = menu.target.clone();
        let agent_id = menu.agent_id.clone();
        content = content.child(
            menu_item(spec, idx == selected_index, bump)
                .on_hover(cx.listener(move |s, is_hovered: &bool, _, cx| {
                    if *is_hovered
                        && let Some(menu) = &mut s.context_menu
                        && context_menu_visible_in_window(menu, window_id, is_main_window)
                        && menu.selected_index != idx
                    {
                        menu.selected_index = idx;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    let target = menu_target
                        .clone()
                        .or_else(|| s.resolve_agent_target(&agent_id));
                    if s.context_menu.as_ref().is_some_and(|m| {
                        context_menu_visible_in_window(m, window_id, is_main_window)
                    }) {
                        s.context_menu = None;
                    }
                    if let Some(target) = target {
                        s.dispatch_agent_action(target, action, window, cx);
                    } else {
                        cx.notify();
                    }
                })),
        );
    }

    placed(rect)
        .id("context-menu-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(
            components::l5_surface()
                .rounded(px(8.0))
                .flex()
                .flex_col()
                .size_full()
                .overflow_hidden()
                .child(top_highlight_seam())
                .child(content),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use akort_client::shadow::atlas::{
        ACCOUNT_CLAUDE_MAX, ACCOUNT_NORTH, AGENT_MAP_VIEW, AGENT_PR_WATCH, ENV_LOCAL,
        HARNESS_CLAUDE, HARNESS_CODEX, MISSION_LIVE,
    };
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
    use gpui::{
        AppContext as _, AssetSource, Keystroke, Modifiers, TestAppContext, VisualContext as _,
        point, size,
    };

    use super::*;
    use crate::RootView;
    use crate::layout::compute_layout;
    use crate::perf::layout_tree;
    use crate::session::{
        HandoffContextMode, HandoffTiming, ToastUndoAction, bootstrap_store, is_watcher_paused,
    };
    use crate::views::shortcuts::register_keybindings;
    use crate::views::tree::{TreeViewState, build_topology, effective_camera, metrics_for_layout};

    const UNBOUND_SHORTCUTS: [&str; 7] = ["⇧⌘O", "⇧⌘G", "⇧↵", "Z", "D", "⇧⌘C", "⌘."];

    fn key_down(stroke: &'static str) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke::parse(stroke).expect("valid keystroke"),
            is_held: false,
            prefer_character_input: false,
        }
    }

    fn open_test_session(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<DesktopSession>, gpui::VisualTestContext) {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session =
            cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        (session, vcx)
    }

    #[test]
    fn context_menu_exposes_exact_ten_actions_with_zero_unbound_shortcuts() {
        let specs = context_menu_specs(false, true, OperationalStopKind::SingleAgent, false, 0);
        assert_eq!(specs.len(), 10);
        let actions: Vec<AgentAction> = specs.iter().map(|s| s.action).collect();
        assert_eq!(actions, AgentAction::ALL);

        assert!(specs[..8].iter().all(|s| !s.destructive));
        assert!(specs[8..].iter().all(|s| s.destructive));
        assert_eq!(specs[0].label, "Open inline");
        assert_eq!(specs[0].shortcut, Some("↵"));
        assert!(specs[1..].iter().all(|s| s.shortcut.is_none()));
        assert_eq!(specs[2].label, "Pin to Grid");
        assert_eq!(specs[4].action, AgentAction::SwitchModel);
        assert_eq!(specs[4].label, "Switch model / hand off…");
        assert_eq!(specs[8].label, "Restart (fresh context)");
        assert_eq!(specs[9].label, "Stop agent");
        assert_eq!(specs[9].icon, "square");

        for selected in 0..AgentAction::ALL.len() {
            for is_pinned in [false, true] {
                for can_pin in [false, true] {
                    for stop_kind in [
                        OperationalStopKind::Watcher,
                        OperationalStopKind::Subtree,
                        OperationalStopKind::SingleAgent,
                    ] {
                        for paused in [false, true] {
                            let rows =
                                context_menu_specs(is_pinned, can_pin, stop_kind, paused, selected);
                            for (idx, row) in rows.iter().enumerate() {
                                if let Some(shortcut) = row.shortcut {
                                    assert!(
                                        !UNBOUND_SHORTCUTS.contains(&shortcut),
                                        "unbound shortcut `{shortcut}` advertised on row {idx}"
                                    );
                                    assert!(
                                        shortcut == "↵" || shortcut == "4/4",
                                        "unexpected shortcut badge `{shortcut}` on row {idx}"
                                    );
                                }
                            }
                            let pin_full = !is_pinned && !can_pin && selected == 2;
                            if !pin_full {
                                assert_eq!(rows[selected].shortcut, Some("↵"));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn context_menu_adapts_pin_state_and_reversible_watcher_labels() {
        let active_watcher_agent = v1::Agent {
            role_key: "watcher".to_owned(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        };
        let paused_watcher_agent = v1::Agent {
            role_key: "watcher".to_owned(),
            state: Some(v1::AgentState::Stopped as i32),
            ..Default::default()
        };
        let queued_watcher_agent = v1::Agent {
            role_key: "watcher".to_owned(),
            state: Some(v1::AgentState::Queued as i32),
            ..Default::default()
        };

        let active = context_menu_specs(
            true,
            false,
            operational_stop_kind(Some(&active_watcher_agent)),
            is_watcher_paused(&active_watcher_agent),
            0,
        );
        assert_eq!(active[2].label, "Unpin from Grid");
        assert_eq!(active[2].shortcut, None);
        assert_eq!(active[9].label, "Pause watcher");
        assert_eq!(active[9].icon, "pause");
        assert!(active[9].destructive);

        for agent in [&paused_watcher_agent, &queued_watcher_agent] {
            let paused = context_menu_specs(
                false,
                true,
                operational_stop_kind(Some(agent)),
                is_watcher_paused(agent),
                9,
            );
            assert_eq!(paused[9].label, "Resume watcher");
            assert_eq!(paused[9].icon, "play");
            assert!(!paused[9].destructive);
            assert_eq!(paused[9].shortcut, Some("↵"));
        }

        let lead_at_limit =
            context_menu_specs(false, false, OperationalStopKind::Subtree, false, 0);
        assert_eq!(lead_at_limit[2].label, "Pin to Grid");
        assert_eq!(lead_at_limit[2].shortcut, Some("4/4"));
        assert_eq!(lead_at_limit[9].label, "Stop subtree");
        assert_eq!(lead_at_limit[9].icon, "square");
        assert!(lead_at_limit[9].destructive);
    }

    #[test]
    fn context_menu_index_stepping_wraps_cleanly() {
        assert_eq!(step_context_menu_index(0, -1, 10), 9);
        assert_eq!(step_context_menu_index(9, 1, 10), 0);
        assert_eq!(step_context_menu_index(3, 1, 10), 4);
        assert_eq!(step_context_menu_index(3, -1, 10), 2);
        assert_eq!(step_context_menu_index(99, 1, 10), 0);
        assert_eq!(step_context_menu_index(99, -1, 10), 8);
    }

    #[gpui::test]
    fn handle_context_menu_key_wraps_ignores_other_keys_and_executes_enter(
        cx: &mut TestAppContext,
    ) {
        let (session, mut vcx) = open_test_session(cx);

        let handled_closed = vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key(s, &key_down("down"), window, cx)
            })
        });
        assert!(!handled_closed);

        session.update(&mut vcx, |s, cx| {
            s.open_context_menu(AGENT_MAP_VIEW.to_owned(), (500.0, 300.0), cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            session.read_with(&vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(0)
        );

        let up_handled = vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key(s, &key_down("up"), window, cx)
            })
        });
        assert!(up_handled);
        assert_eq!(
            session.read_with(&vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(9)
        );

        let down_handled = vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key(s, &key_down("down"), window, cx)
            })
        });
        assert!(down_handled);
        assert_eq!(
            session.read_with(&vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(0)
        );

        for ignored in ["escape", "ctrl-k", "a"] {
            let handled = vcx.update(|window, cx| {
                session.update(cx, |s, cx| {
                    handle_context_menu_key(s, &key_down(ignored), window, cx)
                })
            });
            assert!(!handled, "key `{ignored}` must fall through to root");
        }
        assert!(session.read_with(&vcx, |s, _| s.context_menu.is_some()));

        for _ in 0..7 {
            vcx.update(|window, cx| {
                session.update(cx, |s, cx| {
                    assert!(handle_context_menu_key(s, &key_down("down"), window, cx));
                })
            });
        }
        assert_eq!(
            session.read_with(&vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(7)
        );

        let enter_handled = vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key(s, &key_down("enter"), window, cx)
            })
        });
        assert!(enter_handled);
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(s.context_menu.is_none());
            assert_eq!(s.status_notice.as_deref(), Some("Copied thread link"));
        });
    }

    #[gpui::test]
    fn context_menu_switch_model_opens_route_picker_for_target_agent(cx: &mut TestAppContext) {
        let (session, mut vcx) = open_test_session(cx);
        session.update(&mut vcx, |s, cx| {
            s.open_context_menu(AGENT_MAP_VIEW.to_owned(), (500.0, 300.0), cx);
        });
        vcx.run_until_parked();

        for _ in 0..4 {
            vcx.update(|window, cx| {
                session.update(cx, |s, cx| {
                    assert!(handle_context_menu_key(s, &key_down("down"), window, cx));
                });
            });
        }
        vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                assert!(handle_context_menu_key(s, &key_down("enter"), window, cx));
            });
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(s.context_menu.is_none());
            assert!(s.route_picker_open);
            assert_eq!(s.route_picker_target_agent.as_deref(), Some(AGENT_MAP_VIEW));
        });
    }

    #[gpui::test]
    fn overlay_backdrops_and_cards_occlude_mouse_down_over_tree_cards(cx: &mut TestAppContext) {
        let (session, mut vcx) = open_test_session(cx);

        let (pr_watch_center, scrim_card_center, picker_backdrop_card_center) =
            session.read_with(&vcx, |s, _| {
                let layout = compute_layout(1440.0, 900.0, s.sidebar_collapsed, false);
                let root_id = s
                    .active_mission()
                    .map(|m| m.root_id.clone())
                    .unwrap_or_default();
                let metrics = metrics_for_layout(&layout);
                let topo =
                    build_topology(&s.snapshot.agents, &root_id, None, false, None, layout.mode);
                let tree_layout = layout_tree(&topo.nodes, metrics);
                let camera =
                    effective_camera(&TreeViewState::default(), &layout, tree_layout.world);
                let card_center = |id: &str| {
                    let card = tree_layout.card(id).expect("tree card visible");
                    let (sx, sy) = camera.world_to_screen((card.rect.x, card.rect.y));
                    (
                        layout.panel_body.x + sx + (card.rect.w * camera.zoom) * 0.5,
                        layout.panel_body.y + sy + (card.rect.h * camera.zoom) * 0.5,
                    )
                };
                let pal_rect = palette_rect(&layout);
                let rp_rect = route_picker_rect(&layout);
                let contains = |r: Rect, p: (f32, f32)| {
                    p.0 >= r.x && p.0 <= r.right() && p.1 >= r.y && p.1 <= r.bottom()
                };
                let pr_watch = card_center(AGENT_PR_WATCH);
                let scrim_card = tree_layout
                    .cards
                    .iter()
                    .map(|c| card_center(&c.id))
                    .find(|&p| !contains(pal_rect, p))
                    .expect("tree card behind palette scrim");
                let picker_card = tree_layout
                    .cards
                    .iter()
                    .map(|c| card_center(&c.id))
                    .find(|&p| !contains(rp_rect, p))
                    .expect("tree card behind route picker backdrop");
                (pr_watch, scrim_card, picker_card)
            });

        session.update(&mut vcx, |s, cx| {
            s.open_context_menu(AGENT_MAP_VIEW.to_owned(), (24.0, 60.0), cx);
        });
        vcx.run_until_parked();
        vcx.simulate_click(
            point(px(pr_watch_center.0), px(pr_watch_center.1)),
            Modifiers::default(),
        );
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(s.context_menu.is_none());
            assert!(s.inline_agent.is_none());
            assert_ne!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
        });

        let copy_row_y_offset = 1.0 + 6.0 + 7.0 * 28.0 + 14.0;
        let menu_anchor = (
            (pr_watch_center.0 - 40.0).max(0.0),
            (pr_watch_center.1 - copy_row_y_offset).max(0.0),
        );
        session.update(&mut vcx, |s, cx| {
            s.open_context_menu(AGENT_MAP_VIEW.to_owned(), menu_anchor, cx);
        });
        vcx.run_until_parked();
        vcx.simulate_click(
            point(px(pr_watch_center.0), px(pr_watch_center.1)),
            Modifiers::default(),
        );
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(s.context_menu.is_none());
            assert_eq!(s.status_notice.as_deref(), Some("Copied thread link"));
            assert!(s.inline_agent.is_none());
            assert_ne!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
        });

        session.update(&mut vcx, |s, cx| {
            s.open_context_menu(AGENT_MAP_VIEW.to_owned(), (24.0, 60.0), cx);
        });
        vcx.run_until_parked();
        vcx.simulate_mouse_down(
            point(px(pr_watch_center.0), px(pr_watch_center.1)),
            MouseButton::Right,
            Modifiers::default(),
        );
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert_eq!(
                s.context_menu.as_ref().map(|m| m.agent_id.as_str()),
                Some(AGENT_MAP_VIEW)
            );
        });
        session.update(&mut vcx, |s, cx| {
            s.context_menu = None;
            cx.notify();
        });
        vcx.run_until_parked();

        session.update(&mut vcx, |s, cx| {
            s.command_palette_open = true;
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.simulate_click(
            point(px(scrim_card_center.0), px(scrim_card_center.1)),
            Modifiers::default(),
        );
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.command_palette_open);
            assert!(s.inline_agent.is_none());
        });

        session.update(&mut vcx, |s, cx| {
            s.route_picker_open = true;
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.simulate_click(
            point(
                px(picker_backdrop_card_center.0),
                px(picker_backdrop_card_center.1),
            ),
            Modifiers::default(),
        );
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.route_picker_open);
            assert!(s.inline_agent.is_none());
        });
    }

    #[test]
    fn context_menu_bounds_flip_and_clamp_inside_viewport() {
        let layout = compute_layout(1440.0, 900.0, false, false);
        let normal = menu_rect(&layout, (400.0, 200.0), MENU_H);
        assert_eq!(normal, Rect::new(400.0, 200.0, MENU_W, MENU_H));

        let flipped = menu_rect(&layout, (1400.0, 860.0), MENU_H);
        assert_eq!(
            flipped,
            Rect::new(1400.0 - MENU_W, 860.0 - MENU_H, MENU_W, MENU_H)
        );
        assert!(flipped.right() <= layout.window.w);
        assert!(flipped.bottom() <= layout.window.h);

        let overflow = menu_rect(&layout, (1900.0, 1400.0), MENU_H);
        assert!(overflow.x >= 0.0 && overflow.right() <= layout.window.w);
        assert!(overflow.y >= 0.0 && overflow.bottom() <= layout.window.h);

        let negative = menu_rect(&layout, (-50.0, -30.0), MENU_H);
        assert_eq!(negative.x, 0.0);
        assert_eq!(negative.y, 0.0);
    }

    #[test]
    fn overlay_lucide_icons_exist_in_bundled_assets() {
        let assets = crate::AkortAssets;
        let mut icons = vec![
            "search",
            "layers",
            "arrow-right",
            "arrow-left-right",
            "git-pull-request",
            "git-branch",
            "folder-git-2",
            "monitor",
            "cpu",
            "play",
            "pause",
            "plus",
            "inbox",
            "x",
            "chevron-down",
            "chevron-right",
            "user-round",
            "shield-check",
            "info",
            "settings",
            "check",
            "circle-check",
            "circle-x",
            "rotate-ccw",
            theme::RECONNECTING.glyph,
        ];
        for stop_kind in [
            OperationalStopKind::Watcher,
            OperationalStopKind::Subtree,
            OperationalStopKind::SingleAgent,
        ] {
            for paused in [false, true] {
                for spec in context_menu_specs(false, true, stop_kind, paused, 0) {
                    icons.push(spec.icon);
                }
            }
        }
        for name in icons {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing bundled overlay icon: {path}"
            );
        }
    }

    #[test]
    fn palette_selection_and_scope_cycling_behave_predictably() {
        assert_eq!(step_palette_index(0, 1, 3), 1);
        assert_eq!(step_palette_index(1, 1, 3), 2);
        assert_eq!(step_palette_index(2, 1, 3), 0);
        assert_eq!(step_palette_index(0, -1, 3), 2);
        assert_eq!(step_palette_index(0, 1, 0), 0);

        assert_eq!(active_scope("/slash-cmd"), (None, "/slash-cmd"));
        assert_eq!(active_scope("t: courier"), (Some("t:"), "courier"));
        assert_eq!(active_scope("T:courier"), (Some("t:"), "courier"));

        let mut query = "map".to_owned();
        cycle_palette_scope(&mut query, false);
        assert_eq!(query, "> map");
        cycle_palette_scope(&mut query, false);
        assert_eq!(query, "@ map");
        cycle_palette_scope(&mut query, false);
        assert_eq!(query, "# map");
        cycle_palette_scope(&mut query, false);
        assert_eq!(query, "t: map");
        cycle_palette_scope(&mut query, true);
        assert_eq!(query, "# map");
        cycle_palette_scope(&mut query, true);
        assert_eq!(query, "@ map");
        cycle_palette_scope(&mut query, true);
        assert_eq!(query, "> map");
        cycle_palette_scope(&mut query, true);
        assert_eq!(query, "map");
    }

    #[test]
    fn recovery_outcome_badges_use_plain_human_labels() {
        assert_eq!(
            outcome_badge(Some(
                v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed as i32
            ))
            .0,
            "Resumed"
        );
        assert_eq!(
            outcome_badge(Some(
                v1::RecoveryOutcomeStatus::RecoveryOutcomeStillPaused as i32
            ))
            .0,
            "Paused"
        );
        assert_eq!(
            outcome_badge(Some(
                v1::RecoveryOutcomeStatus::RecoveryOutcomeFailedRetryable as i32
            ))
            .0,
            "Needs retry"
        );
        assert_eq!(
            outcome_badge(Some(
                v1::RecoveryOutcomeStatus::RecoveryOutcomeSkipped as i32
            ))
            .0,
            "Skipped"
        );
        assert_eq!(outcome_badge(None).0, "Paused");
    }

    #[gpui::test]
    fn command_palette_defaults_include_needs_you_prs_commands_and_zero_mission_jargon(
        cx: &mut TestAppContext,
    ) {
        let (session, vcx) = open_test_session(cx);
        let (sections, _) = session.read_with(&vcx, |s, _| build_palette_sections(s));
        let headers: Vec<&str> = sections.iter().map(|(h, _, _)| h.as_str()).collect();
        assert!(headers.contains(&"RECENT"));
        assert!(headers.contains(&"NEEDS YOU"));
        assert!(headers.contains(&"PRS"));
        assert!(headers.contains(&"COMMANDS"));

        let recent_entries = &sections
            .iter()
            .find(|(h, _, _)| h == "RECENT")
            .expect("RECENT section")
            .1;
        assert_eq!(
            recent_entries[0].action,
            PaletteAction::SelectThread(MISSION_LIVE.to_owned())
        );

        let cmd_entries = &sections
            .iter()
            .find(|(h, _, _)| h == "COMMANDS")
            .expect("COMMANDS section")
            .1;
        assert!(cmd_entries.iter().any(|e| {
            e.title == "New thread"
                && e.shortcut.as_ref() == Some(&chord("N"))
                && e.action == PaletteAction::OpenNewThread
        }));
        assert!(cmd_entries.iter().any(|e| {
            e.title == "Switch model / hand off"
                && e.shortcut.as_ref() == Some(&chord("M"))
                && e.action == PaletteAction::OpenRoutePicker
        }));

        for (header, entries, _) in &sections {
            assert!(!header.to_ascii_lowercase().contains("mission"));
            for entry in entries {
                assert!(!entry.title.to_ascii_lowercase().contains("mission"));
                assert!(!entry.metric.to_ascii_lowercase().contains("mission"));
                assert!(!entry.breadcrumb.to_ascii_lowercase().contains("mission"));
            }
        }
    }

    #[gpui::test]
    fn command_palette_text_input_handles_typing_tab_scope_and_enter_execution(
        cx: &mut TestAppContext,
    ) {
        let (session, mut vcx) = open_test_session(cx);
        session.update(&mut vcx, |s, cx| s.toggle_command_palette(cx));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let input = input_for(
                PALETTE_INPUT_KEY,
                TextInputConfig::single_line("Search threads, agents, PRs, or commands…"),
                cx,
            );
            input.update(cx, |i, cx| i.focus(window, cx));
        });
        vcx.run_until_parked();

        vcx.simulate_input("new thread");
        assert_eq!(
            session.read_with(&vcx, |s, _| s.command_palette_query.clone()),
            "new thread"
        );

        vcx.simulate_keystrokes("tab");
        assert_eq!(
            session.read_with(&vcx, |s, _| s.command_palette_query.clone()),
            "> new thread"
        );

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.command_palette_open);
            assert!(s.new_thread_popover_open);
        });
    }

    #[gpui::test]
    fn new_thread_popover_auto_focuses_dismisses_on_scrim_and_creates_thread(
        cx: &mut TestAppContext,
    ) {
        let (session, mut vcx) = open_test_session(cx);
        let initial_missions = session.read_with(&vcx, |s, _| s.snapshot.missions.len());

        session.read_with(&vcx, |s, _| {
            let projects = new_thread::available_projects(s);
            assert_eq!(projects[0].label, "Atlas");
            assert!(projects.iter().any(|p| p.label == "Beacon"));
            let worktrees = new_thread::available_worktrees(s);
            assert_eq!(worktrees.len(), 2);
            assert_eq!(worktrees[0].label, "New worktree");
            assert_eq!(worktrees[0].policy, v1::WorktreePolicy::IsolatedPerLane);
            assert_eq!(worktrees[1].label, "Current branch");
            assert_eq!(worktrees[1].policy, v1::WorktreePolicy::SharedCheckout);
            let envs = new_thread::available_environments(s);
            assert_eq!(envs.len(), 1);
            assert_eq!(envs[0].label, "Local");
            assert_eq!(envs[0].id, s.snapshot.environment_id);
            let routes = new_thread::available_starting_routes(s, &envs[0].id);
            assert!(routes[0].label.starts_with("Default · "));
            assert!(routes[0].route.is_some());
        });

        session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
        vcx.run_until_parked();

        let prompt_focused = vcx.update(|window, cx| {
            let input = input_for(
                new_thread::NEW_THREAD_INPUT_KEY,
                TextInputConfig::composer("What do you want to work on? (optional)"),
                cx,
            );
            input.read(cx).is_focused(window)
        });
        assert!(prompt_focused, "new-thread-prompt must auto-focus on open");

        vcx.simulate_click(point(px(20.0), px(20.0)), Modifiers::default());
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.new_thread_popover_open);
            assert_eq!(s.snapshot.missions.len(), initial_missions);
        });

        session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
        vcx.run_until_parked();
        vcx.simulate_input("Wire handoff metrics");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        let (rt, store) = session.read_with(&vcx, |s, _| {
            assert!(s.new_thread_popover_open);
            assert!(s.new_thread_submitting);
            (s.rt.clone(), s.store.clone())
        });
        let prompt_preserved_in_flight = vcx.update(|_, cx| {
            input_for(
                new_thread::NEW_THREAD_INPUT_KEY,
                TextInputConfig::composer("What do you want to work on? (optional)"),
                cx,
            )
            .read(cx)
            .text()
            .to_owned()
        });
        assert_eq!(prompt_preserved_in_flight, "Wire handoff metrics");
        rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                store.wait_for(|snap| {
                    snap.missions
                        .values()
                        .any(|m| m.title.contains("Wire handoff metrics"))
                }),
            )
            .await
            .expect("created thread arrives in store")
            .expect("store stream alive");
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.new_thread_popover_open);
            assert!(!s.new_thread_submitting);
            assert!(
                s.toasts
                    .iter()
                    .any(|t| t.title.as_ref() == "Thread created"),
                "creating a thread should push a confirmation toast"
            );
        });

        session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
        vcx.run_until_parked();
        assert!(session.read_with(&vcx, |s, _| s.new_thread_popover_open));
        let tertiary = if cfg!(target_os = "macos") {
            "cmd-shift-enter"
        } else {
            "ctrl-shift-enter"
        };
        vcx.simulate_keystrokes(tertiary);
        vcx.run_until_parked();
        rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                store.wait_for(move |snap| snap.missions.len() >= initial_missions + 2),
            )
            .await
            .expect("empty thread arrives in store")
            .expect("store stream alive");
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.new_thread_popover_open);
            assert!(!s.new_thread_submitting);
            assert!(
                s.snapshot
                    .missions
                    .values()
                    .any(|m| m.title == "New thread"),
                "an empty prompt must create a thread with the placeholder title"
            );
        });

        // Verify rejected CreateMission preserves both popover and prompt input text.
        session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
        vcx.run_until_parked();
        vcx.simulate_input("Keep this prompt on failure");
        let input_for_err = vcx.update(|_, cx| {
            input_for(
                new_thread::NEW_THREAD_INPUT_KEY,
                TextInputConfig::composer("What do you want to work on? (optional)"),
                cx,
            )
        });
        let input_for_cb = input_for_err.clone();
        session.update(&mut vcx, |s, cx| {
            s.create_thread_with_callback(
                "proj-nonexistent".to_owned(),
                v1::WorktreePolicy::IsolatedPerLane,
                ENV_LOCAL.to_owned(),
                "Keep this prompt on failure".to_owned(),
                None,
                cx,
                move |accepted, cx| {
                    if accepted {
                        input_for_cb.update(cx, |i, cx| i.sync_external("", cx));
                    }
                    accepted
                },
            );
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(s.new_thread_popover_open);
            assert!(!s.new_thread_submitting);
            assert!(
                s.toasts
                    .iter()
                    .any(|t| t.kind == crate::session::ToastKind::Error),
                "rejected thread creation must show Error toast"
            );
        });
        assert_eq!(
            vcx.update(|_, cx| input_for_err.read(cx).text().to_owned()),
            "Keep this prompt on failure"
        );
        store.close();
    }

    #[gpui::test]
    fn route_picker_lists_live_quotas_auto_selects_context_mode_and_dispatches_handoff(
        cx: &mut TestAppContext,
    ) {
        let (session, mut vcx) = open_test_session(cx);
        let candidates = session.read_with(&vcx, |s, _| {
            route_picker::build_route_candidates(&s.snapshot, Some(AGENT_MAP_VIEW), "")
        });
        assert!(
            candidates.len() >= 5,
            "expected live connected routes, got {}",
            candidates.len()
        );

        let north = candidates
            .iter()
            .find(|c| c.account_key == ACCOUNT_NORTH)
            .expect("codex north candidate");
        assert_eq!(north.quota_remaining_pct, Some(62));
        assert!(
            north.quota_label.starts_with("62% left · resets "),
            "unexpected quota label: {}",
            north.quota_label
        );
        assert!(north.is_current);

        let claude_max = candidates
            .iter()
            .find(|c| c.harness_key == HARNESS_CLAUDE && c.account_key == ACCOUNT_CLAUDE_MAX)
            .expect("claude max candidate");
        assert_eq!(claude_max.quota_remaining_pct, Some(88));
        assert!(
            claude_max.quota_label.starts_with("88% left · resets "),
            "unexpected quota label: {}",
            claude_max.quota_label
        );

        let now = 1_800_000_000_i64;
        let mut future_quota = v1::QuotaWindow {
            used_fraction: 0.38,
            ..Default::default()
        };
        future_quota.measured_at.get_or_insert_default().seconds = now - 7_200;
        future_quota.resets_at.get_or_insert_default().seconds = now + 3 * 3600 + 13 * 60;
        assert_eq!(
            route_picker::format_quota_window_at(&future_quota, now),
            (62, "62% left · resets 3h 13m".to_owned())
        );
        let mut past_quota = v1::QuotaWindow {
            used_fraction: 0.38,
            ..Default::default()
        };
        past_quota.measured_at.get_or_insert_default().seconds = now - 7_200;
        past_quota.resets_at.get_or_insert_default().seconds = now - 60;
        let (past_pct, past_label) = route_picker::format_quota_window_at(&past_quota, now);
        assert_eq!(past_pct, 62);
        assert!(past_label.contains("UTC") && !past_label.contains("1h"));

        let laptop = compute_layout(1440.0, 900.0, false, false);
        let clamped = route_picker::clamped_route_picker_rect(&laptop);
        assert_eq!(clamped.x, 224.0);
        assert_eq!(clamped.w, 484.0);
        assert!(
            clamped.right() <= laptop.panel.x,
            "clamped route picker ({}) must not overlap right panel ({})",
            clamped.right(),
            laptop.panel.x
        );

        let ag = candidates
            .iter()
            .find(|c| c.harness_key == "antigravity")
            .expect("antigravity candidate");
        assert_eq!(
            ag.quota_remaining_pct, None,
            "must never fabricate quota when snapshot has no QuotaWindow"
        );

        session.update(&mut vcx, |s, cx| {
            s.open_route_picker_for(Some(AGENT_MAP_VIEW.to_owned()), cx);
        });
        vcx.run_until_parked();

        let search_focused = vcx.update(|window, cx| {
            let input = input_for(
                route_picker::ROUTE_PICKER_INPUT_KEY,
                TextInputConfig::single_line("Search models, harnesses, or accounts…"),
                cx,
            );
            input.read(cx).is_focused(window)
        });
        assert!(
            search_focused,
            "route-picker-search must auto-focus on open"
        );

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        let after_down = vcx.update(|_, cx| {
            cx.global::<OverlayUiStore>()
                .sessions
                .get(&session.entity_id())
                .map(|s| s.route_picker.selected_index)
        });
        assert_eq!(after_down, Some(1));
        assert_eq!(
            route_picker::route_list_child_index(&candidates, 0),
            Some(1)
        );

        vcx.simulate_input("codex team");
        let mode_same_harness = vcx.update(|_, cx| {
            cx.global::<OverlayUiStore>()
                .sessions
                .get(&session.entity_id())
                .map(|s| s.route_picker.context_mode)
        });
        assert_eq!(
            mode_same_harness,
            Some(HandoffContextMode::FullContext),
            "same-harness target auto-selects FullContext"
        );

        vcx.update(|_, cx| {
            let input = input_for(
                route_picker::ROUTE_PICKER_INPUT_KEY,
                TextInputConfig::single_line("Search models, harnesses, or accounts…"),
                cx,
            );
            input.update(cx, |i, cx| i.clear(cx));
        });
        vcx.run_until_parked();
        vcx.simulate_input("claude opus max");
        let mode_cross_harness = vcx.update(|_, cx| {
            cx.global::<OverlayUiStore>()
                .sessions
                .get(&session.entity_id())
                .map(|s| s.route_picker.context_mode)
        });
        assert_eq!(
            mode_cross_harness,
            Some(HandoffContextMode::SmartSummary),
            "cross-harness target auto-selects SmartSummary"
        );

        let filtered = session.read_with(&vcx, |s, _| {
            route_picker::build_route_candidates(
                &s.snapshot,
                Some(AGENT_MAP_VIEW),
                "claude opus max",
            )
        });
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].harness_key, HARNESS_CLAUDE);

        session.update(&mut vcx, |s, cx| {
            route_picker::confirm_candidate(
                s,
                &filtered[0],
                HandoffTiming::Immediate,
                HandoffContextMode::SmartSummary,
                cx,
            );
        });
        vcx.run_until_parked();
        let (rt, store) = session.read_with(&vcx, |s, _| {
            assert!(!s.route_picker_open);
            assert!(s.route_picker_target_agent.is_none());
            (s.rt.clone(), s.store.clone())
        });
        rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                store.wait_for(|snap| {
                    snap.pins
                        .get(AGENT_MAP_VIEW)
                        .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX)
                }),
            )
            .await
            .expect("immediate handoff repins agent in store")
            .expect("store stream alive");
        });
        store.close();

        let _ = HARNESS_CODEX;
    }

    #[gpui::test]
    fn account_popover_renders_and_dismisses_on_outside_click(cx: &mut TestAppContext) {
        assert_eq!(
            account_popover::display_server_host("https://sync.akort.dev/"),
            "sync.akort.dev"
        );
        assert_eq!(
            account_popover::display_server_host("   "),
            "Not configured"
        );

        let (session, mut vcx) = open_test_session(cx);
        session.update(&mut vcx, |s, cx| {
            s.coordination_account.sync_error = Some("Relay unreachable".to_owned());
            s.toggle_account_popover(cx);
        });
        vcx.run_until_parked();
        assert!(session.read_with(&vcx, |s, _| s.account_popover_open));

        vcx.simulate_click(point(px(1200.0), px(200.0)), Modifiers::default());
        vcx.run_until_parked();
        assert!(!session.read_with(&vcx, |s, _| s.account_popover_open));

        session.update(&mut vcx, |s, cx| {
            s.toggle_account_popover(cx);
            account_popover::open_remote_account_settings(s, cx);
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.account_popover_open);
            assert!(s.settings_open);
            assert_eq!(s.settings_tab, crate::session::SettingsTab::Remote);
            assert!(!s.coordination_account.signed_in);
            assert_eq!(s.coordination_account.user_email, None);
        });
    }

    #[gpui::test]
    fn toasts_render_and_support_hover_undo_and_dismiss(cx: &mut TestAppContext) {
        let (session, mut vcx) = open_test_session(cx);
        let (info_id, undo_id, err_id) = session.update(&mut vcx, |s, cx| {
            let a = s.push_info_toast("Thread created", None, cx);
            let b = s.push_undo_toast(
                "Staged switch to Claude Opus",
                "Undo",
                ToastUndoAction::CancelStagedHandoff {
                    agent_id: AGENT_MAP_VIEW.to_owned(),
                },
                cx,
            );
            let c = s.push_error_toast("Sync failed", Some("Timeout".into()), cx);
            (a, b, c)
        });
        vcx.run_until_parked();

        session.update(&mut vcx, |s, cx| {
            s.set_toast_hovered(info_id, true, cx);
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(s.toasts.iter().any(|t| t.id == info_id && t.hovered));
        });

        session.update(&mut vcx, |s, cx| {
            s.trigger_toast_action(undo_id, cx);
            s.dismiss_toast(err_id, cx);
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.toasts.iter().any(|t| t.id == undo_id));
            assert!(!s.toasts.iter().any(|t| t.id == err_id));
            assert!(s.toasts.iter().any(|t| t.id == info_id));
        });
    }

    #[gpui::test]
    fn window_scoped_context_menu_keys_and_palette_index_are_isolated_per_window(
        cx: &mut TestAppContext,
    ) {
        use crate::session::WindowKey;
        use crate::views::popout::PopoutView;

        let (session, mut main_vcx) = open_test_session(cx);
        let session_id = session.entity_id();
        let main_win_id = main_vcx.window_handle().window_id();
        let mission_id = session.read_with(&main_vcx, |s, _| s.active_mission_id.clone());
        let (_popout, popout_vcx) = cx.add_window_view(|window, cx| {
            PopoutView::new(session.clone(), WindowKey::tree(mission_id), window, cx)
        });
        let mut popout_vcx = popout_vcx.clone();
        let popout_win_id = popout_vcx.window_handle().window_id();
        assert_ne!(main_win_id, popout_win_id);

        session.update(&mut main_vcx, |s, cx| {
            s.command_palette_open = true;
            cx.notify();
        });
        main_vcx.run_until_parked();
        session.update(&mut main_vcx, |_, cx| {
            set_palette_selected_index(session_id, 2, cx);
        });
        popout_vcx.run_until_parked();
        let preserved = main_vcx.update(|_, cx| {
            cx.global::<OverlayUiStore>()
                .sessions
                .get(&session_id)
                .map(|s| s.palette_selected_index)
        });
        assert_eq!(preserved, Some(2));
        session.update(&mut main_vcx, |s, cx| {
            s.command_palette_open = false;
            cx.notify();
        });

        session.update(&mut main_vcx, |s, cx| {
            s.open_context_menu(AGENT_MAP_VIEW.to_owned(), (300.0, 200.0), cx);
        });
        let popout_handled_unscoped = popout_vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key_for_window(s, &key_down("down"), false, window, cx)
            })
        });
        assert!(!popout_handled_unscoped);
        assert_eq!(
            session.read_with(&main_vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(0)
        );
        let main_handled_unscoped = main_vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key_for_window(s, &key_down("down"), true, window, cx)
            })
        });
        assert!(main_handled_unscoped);
        assert_eq!(
            session.read_with(&main_vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(1)
        );

        session.update(&mut popout_vcx, |s, cx| {
            s.open_context_menu_in_window(
                AGENT_PR_WATCH.to_owned(),
                (260.0, 220.0),
                Some(popout_win_id),
                cx,
            );
        });
        let main_handled_popout_menu = main_vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key_for_window(s, &key_down("down"), true, window, cx)
            })
        });
        assert!(!main_handled_popout_menu);
        assert_eq!(
            session.read_with(&popout_vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(0)
        );
        let popout_handled_own_menu = popout_vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key_for_window(s, &key_down("up"), false, window, cx)
            })
        });
        assert!(popout_handled_own_menu);
        assert_eq!(
            session.read_with(&popout_vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(9)
        );
    }
}
