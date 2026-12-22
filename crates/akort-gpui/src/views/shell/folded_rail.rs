//! The 60px folded sidebar.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::brand;
use crate::components::{self, Tone};
use crate::session::{DesktopSession, ManagementView, PanelTab};
use crate::theme::{self, AgentState, radius};
use crate::views::shortcuts::{chord, shift_chord};
use crate::views::{schedules, sidebar};

use super::rail::{rail_icon_button, render_account_avatar_button};

pub(super) fn render_folded_rail(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let home_active = session.visible_management() == Some(ManagementView::Home);
    let needs_active = session.active_tab == PanelTab::NeedsYou
        && !session.panel_collapsed
        && !session.full_page_open();
    let requests = session.owner_requests().len();
    let active_mgmt = session.active_management;

    let mut rail = div()
        .flex()
        .flex_col()
        .items_center()
        .size_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .py(px(10.0))
        .gap(px(8.0))
        .child(
            div()
                .id("folded-brand")
                .debug_selector(|| "folded-brand".to_owned())
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(brand::pin_block_mark(24.0))
                .tooltip(components::text_tooltip("Home"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_home(cx))),
        )
        .child(
            div()
                .id("folded-new")
                .flex()
                .items_center()
                .justify_center()
                .size(px(34.0))
                .rounded(px(radius::BTN))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .child(components::icon("plus", 15.0, theme::INK))
                .tooltip(components::tooltip_with_shortcut("New thread", chord("N")))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_new_thread_popover(cx);
                })),
        )
        .child(
            folded_nav_button("folded-home", "house", home_active)
                .tooltip(components::text_tooltip("Home"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_home(cx))),
        )
        .child(
            folded_nav_button("folded-search", "search", false)
                .tooltip(components::tooltip_with_shortcut(
                    "Command palette",
                    chord("K"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_command_palette(cx))),
        )
        .child(
            folded_nav_button("folded-needs", "inbox", needs_active)
                .relative()
                .children((requests > 0).then(|| {
                    components::count_pill(requests, Tone::Warn)
                        .absolute()
                        .top(px(-3.0))
                        .right(px(-5.0))
                        .h(px(16.0))
                        .min_w(px(16.0))
                        .px(px(4.0))
                }))
                .tooltip(components::tooltip_with_shortcut("Needs you", chord("5")))
                .on_click(
                    cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::NeedsYou, cx)),
                ),
        )
        .child(components::hairline_h().w(px(32.0)))
        .child(
            div()
                .id("folded-projects-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .gap(px(4.0))
                .overflow_y_scroll()
                .children(sidebar::render_folded_project_tiles(session, cx)),
        );

    let docs_active = matches!(active_mgmt, Some(ManagementView::Docs));
    let schedules_active = matches!(active_mgmt, Some(ManagementView::Schedules));
    let active_schedules = schedules::count_active_schedules(&session.snapshot.scheduled_tasks);
    let schedule_dot = (active_schedules > 0).then_some(AgentState::Running.color());
    let import_active = session.import_modal_open;
    let settings_active = session.settings_open && active_mgmt.is_none();

    rail = rail.child(
        div()
            .flex()
            .flex_none()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .child(
                rail_icon_button("folded-import", "archive", import_active, None)
                    .tooltip(components::tooltip_with_shortcut(
                        "Import",
                        shift_chord("I"),
                    ))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.toggle_import_modal(cx);
                    })),
            )
            .child(
                rail_icon_button("folded-docs", "file-text", docs_active, None)
                    .tooltip(components::tooltip_with_shortcut("Docs", shift_chord("D")))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        if s.active_management == Some(ManagementView::Docs) {
                            s.open_management(None, cx);
                        } else {
                            s.open_management(Some(ManagementView::Docs), cx);
                        }
                    })),
            )
            .child(
                rail_icon_button("folded-schedules", "bell", schedules_active, schedule_dot)
                    .tooltip(components::tooltip_with_shortcut(
                        "Schedules",
                        shift_chord("S"),
                    ))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        if s.active_management == Some(ManagementView::Schedules) {
                            s.open_management(None, cx);
                        } else {
                            s.open_schedules(cx);
                        }
                    })),
            )
            .child(render_account_avatar_button(
                "folded-account-avatar",
                session,
                cx,
            ))
            .child(
                div()
                    .id("folded-settings")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded(px(radius::BTN))
                    .bg(if settings_active {
                        theme::SURFACE_ACTIVE
                    } else {
                        theme::NAV
                    })
                    .hover(|s| {
                        s.bg(if settings_active {
                            theme::SURFACE_ACTIVE
                        } else {
                            theme::RAISED
                        })
                    })
                    .cursor_pointer()
                    .child(components::icon(
                        "settings",
                        15.0,
                        if settings_active {
                            theme::INK
                        } else {
                            theme::MUTED
                        },
                    ))
                    .tooltip(components::tooltip_with_shortcut("Settings", chord(",")))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_management(None, cx);
                        s.set_settings_open(true, cx);
                    })),
            ),
    );

    rail.into_any_element()
}

fn folded_nav_button(
    id: &'static str,
    icon_name: &'static str,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    components::icon_button(id, icon_name, active)
        .debug_selector(move || id.to_owned())
        .size(px(34.0))
}
