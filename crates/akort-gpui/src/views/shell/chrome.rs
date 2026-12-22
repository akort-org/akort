//! The 40px header: page title and exit, or thread controls and panel tabs.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::brand;
use crate::components;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use crate::session::{DesktopSession, DetailsSubView, PanelTab};
use crate::theme::{self, AgentState};
use crate::views::placed;
use crate::views::shortcuts::chord;

use super::ShellUiState;
use super::page_header::PageHeader;

/// Room for the panel tabs and Pop out while the panel is hidden.
const COLLAPSED_TABS_W: f32 = 560.0;

pub(super) fn render_chrome(
    session: &DesktopSession,
    layout: &LayoutRects,
    chrome_rect: Rect,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let portrait = layout.mode == LayoutMode::Portrait;

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(if portrait { 6.0 } else { 8.0 }))
        .h_full()
        .px(px(12.0));

    if portrait {
        left = left
            .child(
                div()
                    .id("portrait-drawer-toggle")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .bg(if session.drawer_open {
                        theme::RAISED
                    } else {
                        theme::NAV
                    })
                    .hover(|s| s.bg(theme::RAISED))
                    .cursor_pointer()
                    .child(components::icon(
                        "panel-left",
                        15.0,
                        if session.drawer_open {
                            theme::INK
                        } else {
                            theme::MUTED
                        },
                    ))
                    .tooltip(components::tooltip_with_shortcut(
                        "Toggle sidebar",
                        chord("B"),
                    ))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_drawer(cx))),
            )
            .child(brand::pin_block_mark(18.0));
    } else if layout.folded {
        left = left.child(
            div()
                .id("chrome-sidebar-toggle")
                .flex()
                .items_center()
                .justify_center()
                .size(px(26.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("panel-left", 15.0, theme::MUTED))
                .tooltip(components::tooltip_with_shortcut(
                    "Expand sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        );
    }

    if let Some(page) = PageHeader::for_session(session) {
        left = left.child(
            components::text(theme::size::CHROME + bump, theme::INK, page.title)
                .font_weight(FontWeight::SEMIBOLD),
        );
        let exit = page.exit.map(|exit| {
            div()
                .id(exit.id)
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
                .font_family(theme::FONT_SANS)
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::BODY)
                .cursor_pointer()
                .child(components::icon(exit.icon, 13.0, theme::MUTED))
                .child(exit.label)
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    if s.active_management.is_some() {
                        s.open_management(None, cx);
                    } else {
                        s.set_settings_open(false, cx);
                    }
                }))
        });
        return div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .size_full()
            .pr(px(12.0))
            .bg(theme::NAV)
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(left)
            .children(exit)
            .into_any_element();
    }

    let mission = session
        .active_mission()
        .map_or("No active thread", |m| m.title.as_str())
        .to_owned();
    let paused = session.is_paused();
    let requests = session.owner_requests().len();
    let stage_label = active_stage_label(session);

    let pause_ui = shell_ui.cloned();
    let split_pause = div()
        .flex()
        .flex_row()
        .items_center()
        .w(px(148.0))
        .h(px(28.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(
            div()
                .id("pause-tree")
                .flex_1()
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(8.0))
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if paused { theme::ACCENT } else { theme::BODY })
                .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
                .cursor_pointer()
                .child(components::icon(
                    if paused { "play" } else { "pause" },
                    12.0,
                    if paused { theme::ACCENT } else { theme::MUTED },
                ))
                .child(if paused { "Resume Tree" } else { "Pause Tree" })
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.pause_or_resume_tree(cx))),
        )
        .child(div().w(px(1.0)).h_full().bg(theme::CARD_EDGE))
        .child(
            div()
                .id("pause-tree-chevron")
                .w(px(26.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("chevron-down", 12.0, theme::MUTED))
                .tooltip(components::text_tooltip("Thread controls"))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    if let Some(ui) = &pause_ui {
                        ui.update(cx, |s, cx| {
                            s.pause_menu_open = !s.pause_menu_open;
                            s.stop_all_armed = false;
                            cx.notify();
                        });
                    }
                })),
        );

    let mut mission_el = components::text(theme::size::CHROME + bump, theme::INK, mission)
        .font_weight(FontWeight::SEMIBOLD)
        .truncate();
    if portrait {
        mission_el = mission_el.max_w(px(156.0));
    }

    let regen_btn = (!session.active_mission_id.is_empty()).then(|| {
        let mission_id = session.active_mission_id.clone();
        div()
            .id("chrome-regenerate-title")
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.0))
            .rounded(px(5.0))
            .hover(|s| s.bg(theme::RAISED))
            .cursor_pointer()
            .tooltip(components::text_tooltip("Regenerate title"))
            .child(components::icon("rotate-cw", 12.0, theme::TERTIARY))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.regenerate_mission_title(mission_id.clone(), cx);
            }))
    });

    let stage_pill = div()
        .id("chrome-stage-pill")
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(9.0))
        .rounded_full()
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .text_color(theme::MUTED)
        .cursor_pointer()
        .child(components::icon("list-checks", 12.0, theme::MUTED))
        .child(stage_label)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.active_details = DetailsSubView::Stages;
            s.set_tab(PanelTab::Details, cx);
        }));

    left = left
        .child(mission_el)
        .children(regen_btn)
        .child(stage_pill)
        .child(split_pause);

    if paused {
        left = left.child(
            div()
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .bg(theme::STATUS_PURPLE)
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::ACCENT)
                .child("Paused"),
        );
    }

    let tabs = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .h_full()
        .children(PanelTab::ALL.iter().copied().map(|tab| {
            let active = session.active_tab == tab && layout.panel_visible();
            let mut tab_el = div()
                .id(SharedString::from(format!("tab-{}", tab.label())))
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h_full()
                .px(px(10.0))
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { theme::INK } else { theme::MUTED })
                .hover(|s| s.text_color(theme::INK))
                .cursor_pointer()
                .child(tab.label())
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.set_tab(tab, cx)));

            if tab == PanelTab::NeedsYou && requests > 0 {
                tab_el = tab_el.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(18.0))
                        .min_w(px(18.0))
                        .px(px(5.0))
                        .rounded_full()
                        .bg(theme::STATUS_WARN)
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                        .text_color(AgentState::NeedsYou.color())
                        .child(format!("{requests}")),
                );
            }
            if active {
                tab_el = tab_el.child(
                    div()
                        .absolute()
                        .left(px(6.0))
                        .right(px(6.0))
                        .bottom(px(0.0))
                        .h(px(2.0))
                        .bg(theme::ACCENT),
                );
            }
            tab_el
        }));

    let mut right = div()
        .absolute()
        .right(px(12.0))
        .top(px(0.0))
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0));

    // Inline agent chat owns its own single Pop out button, and non-detachable surfaces omit it.
    if session.inline_agent.is_none() && session.active_popout_key().is_some() {
        let popout_btn = div()
            .id("chrome-popout")
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::BODY)
            .cursor_pointer()
            .child(components::icon("external-link", 12.0, theme::MUTED))
            .child("Pop out")
            .on_click(cx.listener(|s, _: &ClickEvent, window, cx| {
                if s.inline_agent.is_none()
                    && !s.settings_open
                    && let Some(key) = s.active_popout_key()
                {
                    s.open_or_focus_popout(key, window, cx);
                }
            }));
        right = right.child(popout_btn);
    }

    let tabs_rect = if portrait {
        Rect::new(
            (chrome_rect.w * 0.44).round(),
            0.0,
            (chrome_rect.w * 0.44).round(),
            chrome_rect.h,
        )
    } else if !layout.panel_visible() {
        let w = COLLAPSED_TABS_W.min(chrome_rect.w);
        Rect::new(chrome_rect.w - w, 0.0, w, chrome_rect.h)
    } else {
        Rect::new(
            (layout.panel.x - chrome_rect.x + 8.0).max(0.0),
            0.0,
            (layout.panel.w - 110.0).max(160.0),
            chrome_rect.h,
        )
    };

    div()
        .relative()
        .size_full()
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .child(placed(tabs_rect).child(tabs))
        .child(right)
        .into_any_element()
}

fn active_stage_label(session: &DesktopSession) -> String {
    if let Some(counts) = session.active_mission().and_then(|m| m.counts.as_ref()) {
        let total = counts.running + counts.waiting + counts.needs_you + counts.done;
        if total > 0 {
            return format!("Stages · {}/{total}", counts.done);
        }
    }
    "Stages".to_owned()
}
