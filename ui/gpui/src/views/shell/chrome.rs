//! The 40px header: page title and exit, the Settings breadcrumb, or the thread header.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::brand;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutMode, LayoutRects, Rect};
use akort_ui_kit::shortcuts::chord;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::ShellUiState;
use super::models::header::{HeaderContent, HeaderModel};
use super::page_header::PageExit;
use super::settings_header::{render_crumbs, render_scope};
use super::thread_header::{render_thread_controls, render_thread_title};

/// The panel toggle acts only where a landscape thread shows a Control Panel.
pub(super) fn panel_toggle_available(session: &DesktopSession, layout: &LayoutRects) -> bool {
    panel_toggle_shown(session.full_page_open(), layout)
}

pub(super) fn panel_toggle_shown(full_page_open: bool, layout: &LayoutRects) -> bool {
    layout.mode != LayoutMode::Portrait && !full_page_open
}

pub(super) fn render_chrome(
    model: &HeaderModel,
    layout: &LayoutRects,
    chrome_rect: Rect,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Header);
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
                components::icon_button("portrait-drawer-toggle", "panel-left", model.drawer_open)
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

    let (left, right) = match &model.content {
        HeaderContent::Page(page) => {
            let title = components::text(theme::size::HEADING + bump, theme::INK, page.title)
                .font_weight(FontWeight::SEMIBOLD)
                .truncate();
            let exit = page.exit.as_ref();
            (
                left.child(title),
                exit.map(|exit| render_page_exit(exit, cx)),
            )
        }
        HeaderContent::Settings(header) => (
            left.child(render_crumbs(header, layout, cx)),
            Some(render_scope(header, chrome_rect.w, bump)),
        ),
        HeaderContent::Thread(thread) => (
            left.child(render_thread_title(thread, layout, chrome_rect.w, cx)),
            Some(render_thread_controls(
                thread,
                layout,
                chrome_rect.w,
                shell_ui,
                cx,
            )),
        ),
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

fn render_page_exit(exit: &PageExit, cx: &mut Context<DesktopSession>) -> AnyElement {
    let PageExit {
        id, skips_setup, ..
    } = *exit;
    components::ghost_button(id, exit.label)
        .flex_row_reverse()
        .child(components::icon(exit.icon, 13.0, theme::MUTED))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if skips_setup {
                s.skip_setup(cx);
            } else {
                s.open_management(None, cx);
            }
        }))
        .into_any_element()
}
