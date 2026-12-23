//! The expanded sidebar and its shared icon buttons.

use gpui::{
    AnyElement, ClickEvent, Context, Div, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, ListState, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, div, px,
};

use crate::brand;
use crate::components::{self, Tone};
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, ManagementView, PanelTab};
use crate::theme::{self, AgentState, radius};
use crate::views::shortcuts::{chord, shift_chord};
use crate::views::sidebar;

use super::folded_rail::render_folded_rail;
use super::models::rail::RailModel;
use super::settings_rail::render_settings_rail;
use super::{ProjectGroup, ShellUiState};

pub(super) fn render_rail(
    model: &RailModel,
    list: ListState,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Rail);
    if let Some(settings) = &model.settings {
        return render_settings_rail(model, settings, layout, cx);
    }
    if model.folded {
        return render_folded_rail(model, list, cx);
    }
    render_expanded_rail(model, list, layout, shell_ui, cx)
}

fn render_expanded_rail(
    model: &RailModel,
    list: ListState,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let in_drawer = model.in_drawer;
    let new_thread_btn = div()
        .id("rail-new-mission")
        .debug_selector(|| "rail-new-mission".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0))
        .h(px(36.0))
        .mx(px(8.0))
        .mb(px(8.0))
        .px(px(9.0))
        .rounded(px(radius::BTN))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .text_size(theme::type_px(theme::size::NODE_TITLE, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .cursor_pointer()
        .child(components::icon("plus", 14.0, theme::INK))
        .child("New thread")
        .tooltip(components::tooltip_with_shortcut("New thread", chord("N")))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if in_drawer {
                s.set_drawer_open(false, cx);
            }
            s.open_new_thread_popover(cx);
        }));

    let home_row = rail_nav_row("rail-home", "house", "Home", model.home_active, bump)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_home(cx)));

    let search_row = rail_nav_row("rail-search", "search", "Search", false, bump)
        .child(components::keycap(chord("K")))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.set_drawer_open(false, cx);
            s.toggle_command_palette(cx);
        }));

    let projects_list =
        sidebar::render_projects_section(&model.projects, list, shell_ui, in_drawer, bump, cx);

    rail_frame()
        .child(brand_row(model, bump, cx))
        .child(new_thread_btn)
        .child(home_row)
        .child(search_row)
        .child(needs_row(model, bump, cx))
        .child(projects_list)
        .child(bottom_bar(model, cx))
        .into_any_element()
}

pub(super) fn rail_frame() -> Div {
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
}

pub(super) fn brand_row(model: &RailModel, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let in_drawer = model.in_drawer;
    let collapse_btn = components::icon_button(
        if in_drawer {
            "drawer-close"
        } else {
            "rail-collapse"
        },
        "panel-left",
        false,
    )
    .tooltip(components::tooltip_with_shortcut(
        if in_drawer {
            "Close sidebar"
        } else {
            "Collapse sidebar"
        },
        chord("B"),
    ))
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        if in_drawer {
            s.set_drawer_open(false, cx);
        } else {
            s.toggle_sidebar(cx);
        }
    }));

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(crate::layout::CHROME_H))
        .px(px(12.0))
        .mb(px(12.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .id("rail-brand")
                .debug_selector(|| "rail-brand".to_owned())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(28.0))
                .px(px(6.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(brand::pin_block_mark(20.0))
                .child(
                    components::text(theme::size::HEADING + bump, theme::INK, "Akort")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .tooltip(components::text_tooltip("Home"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_home(cx))),
        )
        .child(collapse_btn)
}

pub(super) fn needs_row(
    model: &RailModel,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let (needs_active, requests) = (model.needs_you_active, model.open_requests);
    let mut needs_row = rail_nav_row("rail-needs-you", "inbox", "Needs you", needs_active, bump)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::NeedsYou, cx)));
    if requests > 0 {
        needs_row = needs_row.child(components::count_pill(requests, Tone::Warn));
    }
    needs_row
}

/// The icons below both the app and the Settings sidebar.
pub(super) fn bottom_bar(model: &RailModel, cx: &mut Context<DesktopSession>) -> Div {
    let RailModel {
        in_drawer,
        import_active,
        docs_active,
        schedules_active,
        account_open: usage_active,
        settings_active,
        ..
    } = *model;
    let usage_tooltip = if model.has_sync_error {
        "Usage & Accounts · Sync issue"
    } else {
        "Usage & Accounts"
    };
    let schedule_dot = model
        .has_running_schedule
        .then_some(AgentState::Running.color());
    let usage_dot = model.has_sync_error.then_some(theme::RECONNECT);

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .flex_none()
        .h(px(46.0))
        .px(px(12.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(
            rail_footer_icon_button("rail-import", "archive", import_active, None)
                .tooltip(components::tooltip_with_shortcut(
                    "Import",
                    shift_chord("I"),
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if in_drawer {
                        s.set_drawer_open(false, cx);
                    }
                    s.toggle_import_modal(cx);
                })),
        )
        .child(
            rail_footer_icon_button("rail-docs", "file-text", docs_active, None)
                .tooltip(components::tooltip_with_shortcut("Docs", shift_chord("D")))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if in_drawer {
                        s.set_drawer_open(false, cx);
                    }
                    if s.active_management == Some(ManagementView::Docs) {
                        s.open_management(None, cx);
                    } else {
                        s.open_management(Some(ManagementView::Docs), cx);
                    }
                })),
        )
        .child(
            rail_footer_icon_button("rail-schedules", "bell", schedules_active, schedule_dot)
                .tooltip(components::tooltip_with_shortcut(
                    "Schedules",
                    shift_chord("S"),
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if in_drawer {
                        s.set_drawer_open(false, cx);
                    }
                    if s.active_management == Some(ManagementView::Schedules) {
                        s.open_management(None, cx);
                    } else {
                        s.open_schedules(cx);
                    }
                })),
        )
        .child(
            rail_footer_icon_button("rail-usage", "activity", usage_active, usage_dot)
                .tooltip(components::text_tooltip(usage_tooltip))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if in_drawer {
                        s.set_drawer_open(false, cx);
                    }
                    s.toggle_account_popover(cx);
                })),
        )
        .child(
            rail_footer_icon_button("rail-settings", "settings", settings_active, None)
                .tooltip(components::tooltip_with_shortcut("Settings", chord(",")))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if in_drawer {
                        s.set_drawer_open(false, cx);
                    }
                    s.reopen_settings(cx);
                })),
        )
}

/// A sidebar destination; append a keycap or count as its trailing child.
pub(super) fn rail_nav_row(
    id: impl Into<SharedString>,
    icon_name: &'static str,
    label: impl Into<SharedString>,
    active: bool,
    bump: f32,
) -> Stateful<Div> {
    let color = if active { theme::INK } else { theme::MUTED };
    let icon = components::icon(icon_name, 14.0, color).into_any_element();
    rail_row(id, icon, label, active, bump)
}

/// As [`rail_nav_row`], with any leading picture.
pub(super) fn rail_row(
    id: impl Into<SharedString>,
    lead: AnyElement,
    label: impl Into<SharedString>,
    active: bool,
    bump: f32,
) -> Stateful<Div> {
    let id = id.into();
    let row = div()
        .id(ElementId::from(id.clone()))
        .debug_selector(move || id.to_string())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .h(px(34.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .text_size(theme::type_px(theme::size::NODE_TITLE, bump))
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(px(10.0))
                .child(lead)
                .child(div().min_w_0().truncate().child(label.into())),
        );
    if active {
        row.bg(theme::SURFACE_ACTIVE)
            .text_color(theme::INK)
            .font_weight(FontWeight::MEDIUM)
    } else {
        row.text_color(theme::BODY)
            .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
    }
}

fn rail_badged_icon(
    icon_name: &'static str,
    size: f32,
    active: bool,
    dot_color: Option<theme::Token>,
    dot_ring: theme::Token,
) -> gpui::Div {
    let mut wrap = div()
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .child(components::icon(
            icon_name,
            size,
            if active { theme::INK } else { theme::MUTED },
        ));
    if let Some(color) = dot_color {
        wrap = wrap.child(
            div()
                .absolute()
                .right(px(-3.0))
                .top(px(-1.0))
                .size(px(6.0))
                .rounded_full()
                .bg(color)
                .border_1()
                .border_color(dot_ring),
        );
    }
    wrap
}

fn rail_footer_icon_button(
    id: &'static str,
    icon_name: &'static str,
    active: bool,
    dot_color: Option<theme::Token>,
) -> gpui::Stateful<gpui::Div> {
    let bg = if active {
        theme::SURFACE_ACTIVE
    } else {
        theme::NAV
    };
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .justify_center()
        .h(px(32.0))
        .rounded(px(radius::BTN))
        .bg(bg)
        .hover(|s| {
            s.bg(if active {
                theme::SURFACE_ACTIVE
            } else {
                theme::RAISED
            })
        })
        .cursor_pointer()
        .child(rail_badged_icon(icon_name, 15.0, active, dot_color, bg))
}

pub(super) fn rail_icon_button(
    id: &'static str,
    icon_name: &'static str,
    active: bool,
    dot_color: Option<theme::Token>,
) -> gpui::Stateful<gpui::Div> {
    let bg = if active {
        theme::SURFACE_ACTIVE
    } else {
        theme::NAV
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.0))
        .rounded(px(radius::BTN))
        .bg(bg)
        .hover(|s| {
            s.bg(if active {
                theme::SURFACE_ACTIVE
            } else {
                theme::RAISED
            })
        })
        .cursor_pointer()
        .child(rail_badged_icon(icon_name, 14.0, active, dot_color, bg))
}

pub(super) fn render_account_avatar_button(
    id: &'static str,
    model: &RailModel,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let active = model.account_open;
    let tooltip_label = if model.has_sync_error {
        "Account · Sync issue"
    } else {
        "Account"
    };
    let mut avatar = div()
        .id(id)
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded_full()
        .bg(if active { theme::RAISED } else { theme::PANEL })
        .border_1()
        .border_color(if active {
            theme::HOVER_EDGE
        } else {
            theme::CARD_EDGE
        })
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .tooltip(components::text_tooltip(tooltip_label))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_account_popover(cx)));

    if let Some(initials) = model.initials.clone() {
        avatar = avatar.child(
            components::text(theme::size::MONO_COUNTER, theme::INK, initials)
                .font_weight(FontWeight::SEMIBOLD),
        );
    } else {
        avatar = avatar.child(components::icon("user-round", 14.0, theme::MUTED));
    }

    if model.has_sync_error {
        avatar = avatar.child(
            div()
                .absolute()
                .right(px(-1.0))
                .top(px(-1.0))
                .size(px(6.0))
                .rounded_full()
                .bg(theme::RECONNECT),
        );
    }

    avatar.into_any_element()
}

pub fn grouped_projects(session: &DesktopSession, active_only: bool) -> Vec<ProjectGroup> {
    sidebar::grouped_projects(session, active_only).active
}
