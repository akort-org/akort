//! The expanded sidebar and its shared icon buttons.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use crate::brand;
use crate::components;
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, ManagementView, PanelTab};
use crate::theme::{self, AgentState};
use crate::views::shortcuts::{chord, shift_chord};
use crate::views::{schedules, sidebar};

use super::folded_rail::render_folded_rail;
use super::{ProjectGroup, ShellUiState};

pub(super) fn render_rail(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if layout.folded {
        return render_folded_rail(session, layout, cx);
    }
    render_expanded_rail_content(session, layout, shell_ui, false, cx)
}

pub(super) fn render_expanded_rail_content(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    in_drawer: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let requests = session.owner_requests().len();
    let active_mgmt = session.active_management;

    let collapse_btn = div()
        .id(if in_drawer {
            "drawer-close"
        } else {
            "rail-collapse"
        })
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(px(6.0))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .child(components::icon("panel-left", 15.0, theme::MUTED))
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

    let brand_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(crate::layout::CHROME_H))
        .px(px(12.0))
        .mb(px(10.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(brand::pin_block_mark(22.0))
                .child(
                    components::text(theme::size::HEADING + bump, theme::INK, "Akort")
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(collapse_btn);

    let new_thread_btn = div()
        .id("rail-new-mission")
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(32.0))
        .mx(px(10.0))
        .mb(px(8.0))
        .rounded(px(8.0))
        .bg(theme::TILE)
        .border_1()
        .border_color(theme::LINE)
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .text_size(theme::type_px(theme::size::CHROME, bump))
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

    let search_row = div()
        .id("rail-search")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(theme::MUTED)
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("search", 14.0, theme::MUTED))
                .child("Search"),
        )
        .child(components::keycap(chord("K")))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.set_drawer_open(false, cx);
            s.toggle_command_palette(cx);
        }));

    let needs_active = session.active_tab == PanelTab::NeedsYou && !session.full_page_open();
    let mut needs_row = div()
        .id("rail-needs-you")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .bg(if needs_active {
            theme::PANEL
        } else {
            theme::NAV
        })
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(if needs_active {
            theme::INK
        } else {
            theme::MUTED
        })
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    "inbox",
                    14.0,
                    if needs_active {
                        theme::INK
                    } else {
                        theme::MUTED
                    },
                ))
                .child("Needs you"),
        )
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::NeedsYou, cx)));

    if requests > 0 {
        needs_row = needs_row.child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .h(px(18.0))
                .min_w(px(20.0))
                .px(px(6.0))
                .rounded_full()
                .bg(theme::STATUS_WARN)
                .font_family(theme::FONT_MONO)
                .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                .text_color(AgentState::NeedsYou.color())
                .child(format!("{requests}")),
        );
    }

    let projects_list = sidebar::render_projects_section(session, layout, shell_ui, in_drawer, cx);

    let import_active = session.import_modal_open;
    let docs_active = matches!(active_mgmt, Some(ManagementView::Docs));
    let schedules_active = matches!(active_mgmt, Some(ManagementView::Schedules));
    let active_schedules = schedules::count_active_schedules(&session.snapshot.scheduled_tasks);
    let usage_active = session.account_popover_open;
    let settings_active = session.settings_open && active_mgmt.is_none();
    let usage_tooltip = if session.coordination_account.sync_error.is_some() {
        "Usage & Accounts · Sync issue"
    } else {
        "Usage & Accounts"
    };
    let schedule_dot = (active_schedules > 0).then_some(AgentState::Running.color());
    let usage_dot = session
        .coordination_account
        .sync_error
        .is_some()
        .then_some(theme::RECONNECT);

    let bottom_bar = div()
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
                    s.open_management(None, cx);
                    s.set_settings_open(true, cx);
                })),
        );

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .child(brand_row)
        .child(new_thread_btn)
        .child(search_row)
        .child(needs_row)
        .child(projects_list)
        .child(bottom_bar)
        .into_any_element()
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
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .justify_center()
        .h(px(32.0))
        .rounded(px(8.0))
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
        .rounded(px(6.0))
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
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let account = &session.coordination_account;
    let active = session.account_popover_open;
    let tooltip_label = if account.sync_error.is_some() {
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

    if account.signed_in {
        let initials = account
            .user_initials
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("AK")
            .to_owned();
        avatar = avatar.child(
            components::text(theme::size::MONO_COUNTER, theme::INK, initials)
                .font_weight(FontWeight::SEMIBOLD),
        );
    } else {
        avatar = avatar.child(components::icon("user-round", 14.0, theme::MUTED));
    }

    if account.sync_error.is_some() {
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
