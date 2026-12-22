//! The 40px header: page title and exit, or the thread header.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use crate::brand;
use crate::components;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use crate::session::DesktopSession;
use crate::theme;
use crate::views::shortcuts::chord;

use super::ShellUiState;
use super::page_header::{PageExit, PageHeader};
use super::thread_header::{render_thread_controls, render_thread_title};

/// The panel toggle acts only where a landscape thread shows a Control Panel.
pub(super) fn panel_toggle_available(session: &DesktopSession, layout: &LayoutRects) -> bool {
    layout.mode != LayoutMode::Portrait && !session.full_page_open()
}

pub(super) fn render_chrome(
    session: &DesktopSession,
    layout: &LayoutRects,
    chrome_rect: Rect,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Header);
    let bump = layout.type_bump;
    let mut left = div()
        .debug_selector(|| "chrome-left".to_owned())
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .items_center()
        .gap(px(8.0))
        .h_full();
    if layout.mode == LayoutMode::Portrait {
        left = left
            .child(
                components::icon_button(
                    "portrait-drawer-toggle",
                    "panel-left",
                    session.drawer_open,
                )
                .tooltip(components::tooltip_with_shortcut(
                    "Toggle sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_drawer(cx))),
            )
            .child(
                div()
                    .id("chrome-home")
                    .flex_none()
                    .cursor_pointer()
                    .child(brand::pin_block_mark(18.0))
                    .tooltip(components::text_tooltip("Home"))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_home(cx))),
            );
    } else if layout.folded {
        left = left.child(
            components::icon_button("chrome-sidebar-toggle", "panel-left", false)
                .tooltip(components::tooltip_with_shortcut(
                    "Expand sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        );
    }

    let (left, right) = if let Some(page) = PageHeader::for_session(session) {
        let title = components::text(theme::size::HEADING + bump, theme::INK, page.title)
            .font_weight(FontWeight::SEMIBOLD)
            .truncate();
        (
            left.child(title),
            page.exit.map(|exit| render_page_exit(exit, cx)),
        )
    } else {
        (
            left.child(render_thread_title(session, layout, chrome_rect.w, cx)),
            Some(render_thread_controls(
                session,
                layout,
                chrome_rect.w,
                shell_ui,
                cx,
            )),
        )
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .size_full()
        .px(px(12.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .children(right)
        .into_any_element()
}

fn render_page_exit(exit: PageExit, cx: &mut Context<DesktopSession>) -> AnyElement {
    components::ghost_button(exit.id, exit.label)
        .flex_row_reverse()
        .child(components::icon(exit.icon, 13.0, theme::MUTED))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            if s.active_management.is_some() {
                s.open_management(None, cx);
            } else {
                s.set_settings_open(false, cx);
            }
        }))
        .into_any_element()
}
