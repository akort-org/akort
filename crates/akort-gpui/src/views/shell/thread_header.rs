//! Thread header: project crumb, title, state, panel tabs and thread controls.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components::{self, Tone};
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, DetailsSubView, PanelTab};
use crate::theme::{self, AgentState, radius};
use crate::views::shortcuts::{chord, shift_chord};
use crate::views::sidebar;

use super::ShellUiState;
use super::chrome::panel_toggle_available;

const PAD: f32 = 12.0;
const GAP: f32 = 6.0;
const ICON_BTN: f32 = 28.0;
/// Below this header width the project name and stages pill give way to the title.
const ROOMY_W: f32 = 900.0;
/// Header width kept for the title before the tabs start to scroll.
const TITLE_MIN_W: f32 = 200.0;

/// Inline agent chat owns its own Pop out button, and non-detachable surfaces omit it.
fn popout_available(session: &DesktopSession) -> bool {
    session.inline_agent.is_none() && session.active_popout_key().is_some()
}

/// Distance from the window's right edge to the Pause button's right edge.
pub(super) fn pause_right_inset(session: &DesktopSession, layout: &LayoutRects) -> f32 {
    let icons = usize::from(popout_available(session))
        + usize::from(panel_toggle_available(session, layout));
    PAD + icons as f32 * (ICON_BTN + GAP)
}

fn stage_progress(session: &DesktopSession) -> Option<(u64, u64)> {
    let counts = session.active_mission()?.counts.as_ref()?;
    let total = counts.running + counts.waiting + counts.needs_you + counts.done;
    (total > 0).then_some((counts.done, total))
}

fn thread_state_pill(session: &DesktopSession) -> Option<gpui::Div> {
    if session.is_paused() {
        let tone = Tone::Accent;
        return Some(components::state_pill("Paused", tone.fg(), tone.fill()));
    }
    let state = sidebar::thread_state(session, &session.active_mission_id)?;
    let running = session
        .active_mission()
        .and_then(|m| m.counts.as_ref())
        .map_or(0, |c| c.running);
    let label = if state == AgentState::Running {
        format!("{running} running")
    } else {
        state.label().to_owned()
    };
    Some(components::state_pill(label, state.color(), state.fill()))
}

pub(super) fn render_thread_title(
    session: &DesktopSession,
    layout: &LayoutRects,
    width: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let title = session
        .active_mission()
        .map_or("No active thread", |m| m.title.as_str())
        .to_owned();
    let mut row = div()
        .group("thread-title")
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(8.0));
    if let Some((name, icon)) = sidebar::active_thread_project(session, 20.0, cx) {
        row = row.child(icon);
        if width >= ROOMY_W {
            row = row
                .child(
                    components::text(theme::size::NODE_TITLE + bump, theme::MUTED, name)
                        .flex_none()
                        .max_w(px(140.0))
                        .truncate(),
                )
                .child(components::text(
                    theme::size::NODE_TITLE + bump,
                    theme::TERTIARY,
                    "/",
                ));
        }
    }
    row = row.child(
        div()
            .id("chrome-thread-title")
            .min_w_0()
            .child(
                components::text(theme::size::NODE_TITLE + bump, theme::INK, title.clone())
                    .font_weight(FontWeight::MEDIUM)
                    .truncate(),
            )
            .tooltip(components::text_tooltip(title)),
    );
    let Some(mission_id) = session
        .active_mission()
        .map(|_| session.active_mission_id.clone())
    else {
        return row.into_any_element();
    };
    row = row.children(thread_state_pill(session));
    if width >= ROOMY_W {
        row = row.child(render_stages_pill(session, bump, cx));
    }
    row.child(
        components::icon_button("chrome-regenerate-title", "rotate-cw", false)
            .invisible()
            .group_hover("thread-title", |s| s.visible())
            .tooltip(components::text_tooltip("Regenerate title"))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.regenerate_mission_title(mission_id.clone(), cx);
            })),
    )
    .into_any_element()
}

fn render_stages_pill(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let progress = stage_progress(session);
    let tooltip = progress.map_or_else(
        || "Open stages".to_owned(),
        |(done, total)| format!("Open stages · {done} of {total} done"),
    );
    let label = match progress {
        Some((done, total)) => components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            format!("{done}/{total}"),
        ),
        None => components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, "Stages"),
    };
    div()
        .id("chrome-stage-pill")
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(20.0))
        .px(px(8.0))
        .rounded_full()
        .bg(theme::RAISED)
        .hover(|s| s.bg(theme::SURFACE_ACTIVE))
        .cursor_pointer()
        .child(components::icon("list-checks", 12.0, theme::MUTED))
        .child(label)
        .tooltip(components::text_tooltip(tooltip))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.active_details = DetailsSubView::Stages;
            s.set_tab(PanelTab::Details, cx);
        }))
        .into_any_element()
}

pub(super) fn render_thread_controls(
    session: &DesktopSession,
    layout: &LayoutRects,
    width: f32,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut right = div()
        .debug_selector(|| "chrome-right".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(GAP))
        .max_w(px((width - TITLE_MIN_W).max(width * 0.6)))
        .child(
            div()
                .id("chrome-tabs")
                .min_w_0()
                .flex_shrink(1.0)
                .overflow_x_scroll()
                .child(render_tabs(session, layout, cx)),
        )
        .child(render_pause_split(session, layout.type_bump, shell_ui, cx));
    if popout_available(session) {
        right = right.child(
            components::icon_button("chrome-popout", "external-link", false)
                .tooltip(components::tooltip_with_shortcut(
                    "Pop out",
                    shift_chord("O"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, window, cx| {
                    if s.inline_agent.is_none()
                        && !s.settings_open
                        && let Some(key) = s.active_popout_key()
                    {
                        s.open_or_focus_popout(key, window, cx);
                    }
                })),
        );
    }
    if panel_toggle_available(session, layout) {
        let open = layout.panel_visible();
        right = right.child(
            components::icon_button("chrome-panel-toggle", "panel-right", false)
                .debug_selector(|| "chrome-panel-toggle".to_owned())
                .tooltip(components::tooltip_with_shortcut(
                    if open {
                        "Hide side panel"
                    } else {
                        "Show side panel"
                    },
                    chord("J"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_panel(cx))),
        );
    }
    right.into_any_element()
}

fn render_tabs(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let requests = session.owner_requests().len();
    let tabs: Vec<_> = PanelTab::ALL
        .iter()
        .copied()
        .map(|tab| {
            let active = session.active_tab == tab && layout.panel_visible();
            let id = format!("tab-{}", tab.label());
            let mut segment =
                components::segment(SharedString::from(id.clone()), tab.label(), active)
                    .debug_selector(move || id)
                    .text_size(theme::type_px(theme::size::CHROME, layout.type_bump))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.set_tab(tab, cx)));
            if tab == PanelTab::NeedsYou && requests > 0 {
                segment = segment.child(components::count_pill(requests, Tone::Warn).h(px(16.0)));
            }
            segment
        })
        .collect();
    components::segmented(tabs)
}

fn render_pause_split(
    session: &DesktopSession,
    bump: f32,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let paused = session.is_paused();
    let pause_ui = shell_ui.cloned();
    let (icon, label, tooltip) = if paused {
        ("play", "Resume", "Resume every agent in this thread")
    } else {
        ("pause", "Pause", "Pause every agent in this thread")
    };
    div()
        .debug_selector(|| "chrome-pause".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .h(px(ICON_BTN))
        .rounded(px(radius::BTN))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            div()
                .id("pause-tree")
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .pl(px(10.0))
                .pr(px(6.0))
                .rounded_l(px(radius::BTN - 1.0))
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if paused { theme::ACCENT } else { theme::BODY })
                .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
                .cursor_pointer()
                .child(components::icon(
                    icon,
                    12.0,
                    if paused { theme::ACCENT } else { theme::MUTED },
                ))
                .child(label)
                .tooltip(components::tooltip_with_shortcut(tooltip, shift_chord("P")))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.pause_or_resume_tree(cx))),
        )
        .child(
            div()
                .id("pause-tree-chevron")
                .debug_selector(|| "pause-tree-chevron".to_owned())
                .w(px(22.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .rounded_r(px(radius::BTN - 1.0))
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
        )
        .into_any_element()
}
