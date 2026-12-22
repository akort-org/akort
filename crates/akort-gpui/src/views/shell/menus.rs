//! Dropdowns anchored to the chrome.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::{LayoutRects, Rect};
use crate::session::DesktopSession;
use crate::theme::{self, radius};
use crate::views::placed;
use crate::views::shortcuts::shift_chord;

use super::ShellUiState;
use super::thread_header::pause_right_inset;

const MENU_W: f32 = 240.0;

pub(super) fn render_shell_dropdowns(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ui = shell_ui.read(cx);
    let pause_open = ui.pause_menu_open;
    let stop_armed = ui.stop_all_armed;
    if !pause_open {
        return div().into_any_element();
    }
    let bump = layout.type_bump;
    let paused = session.is_paused();
    let dismiss_ui = shell_ui.clone();

    let active_mission_id =
        (!session.active_mission_id.is_empty()).then(|| session.active_mission_id.clone());
    let active_thread_id = session
        .inline_agent
        .as_ref()
        .map(|t| t.thread_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| session.coordinator_thread_id());
    let extra_rows =
        usize::from(active_mission_id.is_some()) + usize::from(active_thread_id.is_some());
    let menu_x = (layout.window.w - pause_right_inset(session, layout) - MENU_W).max(8.0);
    let menu_h = (if stop_armed { 166.0 } else { 126.0 }) + (extra_rows as f32 * 34.0);
    let ui_pause = shell_ui.clone();
    let ui_resume = shell_ui.clone();
    let ui_regen = shell_ui.clone();
    let ui_clear = shell_ui.clone();
    let ui_stop = shell_ui.clone();
    let ui_confirm = shell_ui.clone();

    let mut menu = components::l5_surface()
        .flex()
        .flex_col()
        .size_full()
        .p(px(6.0))
        .gap(px(2.0))
        .child(
            div()
                .id("menu-pause-tree")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::INK,
                    if paused {
                        "Resume thread"
                    } else {
                        "Pause thread"
                    },
                ))
                .child(components::keycap(shift_chord("P")))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.pause_or_resume_tree(cx);
                    ui_pause.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        )
        .child(
            div()
                .id("menu-resume-all")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    "Resume all",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.resume_active_tree(cx);
                    ui_resume.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );

    if let Some(mission_id) = active_mission_id {
        menu = menu.child(
            div()
                .id("menu-regenerate-title")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("rotate-cw", 12.0, theme::ACCENT))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    "Regenerate title",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.regenerate_mission_title(mission_id.clone(), cx);
                    ui_regen.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );
    }

    if let Some(thread_id) = active_thread_id {
        menu = menu.child(
            div()
                .id("menu-clear-context")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("rotate-ccw", 12.0, theme::MUTED))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    "Clear context",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.clear_context_for_thread(thread_id.clone(), cx);
                    ui_clear.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );
    }

    menu = menu.child(components::hairline_h().my(px(4.0))).child(
        div()
            .id("menu-stop-all")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(32.0))
            .px(px(10.0))
            .rounded(px(radius::BTN))
            .text_color(if stop_armed {
                theme::DANGER
            } else {
                theme::BODY
            })
            .hover(|s| s.bg(theme::STATUS_RED).text_color(theme::DANGER))
            .cursor_pointer()
            .child(
                div()
                    .text_size(theme::type_px(theme::size::CHROME, bump))
                    .child("Stop all agents"),
            )
            .child(components::keycap(shift_chord(".")))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                ui_stop.update(cx, |u, cx| {
                    u.stop_all_armed = true;
                    cx.notify();
                });
            })),
    );

    if stop_armed {
        menu = menu.child(
            div()
                .id("menu-stop-all-confirm")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .bg(theme::STATUS_RED)
                .cursor_pointer()
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::DANGER,
                        "Confirm stop all active agents",
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.stop_all_agents(cx);
                    ui_confirm.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );
    }

    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .child(
            placed(layout.window)
                .id("shell-dropdown-backdrop")
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    dismiss_ui.update(cx, |s, cx| {
                        s.close_menus();
                        cx.notify();
                    });
                })),
        )
        .child(
            placed(Rect::new(menu_x, layout.chrome.h + 4.0, MENU_W, menu_h))
                .debug_selector(|| "thread-menu".to_owned())
                .child(menu),
        )
        .into_any_element()
}
