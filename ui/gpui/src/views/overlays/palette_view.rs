//! Command palette surface.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FocusHandle, Focusable as _, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::project_icon::{project_wants_favicon, render_project_icon};
use akort_ui_kit::surface::placed;
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface, favicon_cache_key};
use akort_ui_session::session::{DesktopSession, PanelTab};

use super::{
    PaletteAction, SCOPE_CHIPS, activate_palette_action, active_scope, cycle_palette_scope,
    move_palette_selection, overlay_keycap, palette_input, palette_rect, palette_selected_index,
    palette_settings, set_palette_selected_index,
};

pub(super) fn render_command_palette(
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

    let (sections, running_count) = palette_settings::sections(session, cx);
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
        .rounded(px(radius::INPUT))
        .bg(theme::PANEL)
        .border_1()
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

    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Palette);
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
                    FaviconCache::ensure_loaded(
                        FaviconSurface::Palette,
                        &picon.id,
                        &key,
                        session,
                        cx,
                    )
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
                    .rounded(px(radius::CHIP))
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
                    .rounded(px(radius::BTN))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::HIGHLIGHT))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::ACCENT,
                        format!("Show all {running_count} agents"),
                    ))
                    .child(components::icon("arrow-right", 12.0, theme::ACCENT))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.set_tab(PanelTab::Tree, cx);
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
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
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
        components::pill_chip(metric_str, false).into_any_element()
    } else {
        components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, metric_str)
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
        .rounded(px(radius::BTN))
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
