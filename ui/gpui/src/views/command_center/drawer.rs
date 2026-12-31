//! The Command Center over any thread: a title bar and one scroll area with every section.

mod content;
pub(crate) mod model;

use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    Animation, AnimationExt as _, AnyElement, ClickEvent, Context, Div, Entity, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    px,
};

use super::keys::{CenterUi, DrawnRow, EVENT_STRIDE, handle_key};
use super::rows::{
    self, ActionCallback, ClickCallback, DRAWER_ANIM_MS, DRAWER_BORDER, DRAWER_FULL_BELOW,
    DRAWER_HEADER_H, DRAWER_SLIDE_PX, DRAWER_SURFACE, DRAWER_WIDE_WIDTH, DRAWER_WIDTH,
};
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutMode, LayoutRects, Rect};
use akort_ui_kit::perf::ease_out_quint;
use akort_ui_kit::surface::placed;
use akort_ui_kit::theme;
use akort_ui_session::command_center::Action;
use akort_ui_session::session::{CommandCenterView, DesktopSession};
use content::Rows;
use model::{CenterModel, Line, RowKey, lines};

const BODY_PAD: f32 = 16.0;

/// The panel at the right edge, between the header and the status bar.
pub(crate) fn drawer_rect(layout: &LayoutRects) -> Rect {
    let window_w = layout.window.w;
    let width = if window_w < DRAWER_FULL_BELOW {
        window_w
    } else if layout.mode == LayoutMode::Wide {
        DRAWER_WIDE_WIDTH
    } else {
        DRAWER_WIDTH
    };
    let top = layout.chrome.bottom();
    let height = (layout.status.y - top).max(0.0);
    Rect::new(window_w - width, top, width, height)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// Fills the window: whatever is beside the panel only closes it.
pub(crate) fn render_drawer(
    session: &DesktopSession,
    model: &CenterModel,
    layout: &LayoutRects,
    ui: &Entity<CenterUi>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let rect = drawer_rect(layout);
    let bump = layout.type_bump;
    let panel = placed(rect)
        .id("cc-drawer")
        .debug_selector(|| "cc-drawer".to_owned())
        .occlude()
        .flex()
        .flex_col()
        .bg(DRAWER_SURFACE)
        .border_l_1()
        .border_color(DRAWER_BORDER)
        .shadow_lg()
        .child(render_title_bar(bump, cx))
        .child(render_body(session, model, bump, ui, cx));
    let panel = if model.reduce_motion {
        panel.into_any_element()
    } else {
        let tracker = ui.read(cx).tracker.clone();
        panel
            .with_animation(
                "cc-drawer-enter",
                Animation::new(Duration::from_millis(DRAWER_ANIM_MS)).with_easing(ease_out_quint),
                move |panel, delta| {
                    // The animation always ends with a frame at exactly 1.
                    tracker.note_entrance(delta >= 1.0);
                    let slide = DRAWER_SLIDE_PX * (1.0 - delta);
                    panel.opacity(delta).left(px(rect.x + slide))
                },
            )
            .into_any_element()
    };
    let focus = ui.read(cx).focus.clone();
    let keys = ui.clone();
    div()
        .id("cc-drawer-layer")
        .absolute()
        .inset_0()
        .track_focus(&focus)
        .on_key_down(cx.listener(move |session, event, _, cx| {
            handle_key(&keys, session, event, cx);
        }))
        .child(render_click_catcher(cx))
        .child(panel)
        .into_any_element()
}

fn render_click_catcher(cx: &mut Context<DesktopSession>) -> AnyElement {
    div()
        .id("cc-drawer-backdrop")
        .debug_selector(|| "cc-drawer-backdrop".to_owned())
        .absolute()
        .inset_0()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            session.close_command_center(cx);
        }))
        .into_any_element()
}

/// Opens the page on every project, because the drawer showed every project.
fn open_page(
    session: &mut DesktopSession,
    view: CommandCenterView,
    cx: &mut Context<DesktopSession>,
) {
    session.center.project = None;
    session.open_command_center(view, cx);
}

fn view_all(view: CommandCenterView, cx: &mut Context<DesktopSession>) -> ClickCallback {
    Box::new(cx.listener(move |session, _: &ClickEvent, _, cx| open_page(session, view, cx)))
}

fn render_title_bar(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let expand = components::icon_button("cc-drawer-expand", "maximize-2", false)
        .debug_selector(|| "cc-drawer-expand".to_owned())
        .tooltip(components::text_tooltip("Open the full page"))
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
            open_page(session, CommandCenterView::Overview, cx);
        }));
    let close = components::icon_button("cc-drawer-close", "x", false)
        .debug_selector(|| "cc-drawer-close".to_owned())
        .tooltip(components::text_tooltip("Close"))
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
            session.close_command_center(cx);
        }));
    rows::row_flex()
        .flex_none()
        .h(px(DRAWER_HEADER_H))
        .px(px(BODY_PAD))
        .justify_between()
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::heading(
            theme::size::HEADING + bump,
            "Command Center",
        ))
        .child(
            rows::row_flex()
                .flex_none()
                .gap(px(4.0))
                .child(components::keycap("Esc"))
                .child(expand)
                .child(close),
        )
        .into_any_element()
}

fn render_body(
    session: &DesktopSession,
    model: &CenterModel,
    bump: f32,
    ui: &Entity<CenterUi>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let lines = lines(model);
    // The probe is child 0 of the scroll area, so every line comes one later.
    let drawn = lines.iter().enumerate().filter_map(|(at, line)| {
        let key = line.key(model)?;
        Some(DrawnRow {
            key,
            child: at + 1,
            offer: line.offer(model),
        })
    });
    let drawn: Vec<DrawnRow> = drawn.collect();
    let (scroll, frame) = ui.update(cx, |ui, _| {
        ui.set_drawn(drawn, &model.recent.view.items);
        let frame = ui.tracker.begin_frame(ui.scroll.clone(), EVENT_STRIDE);
        (ui.scroll.clone(), frame)
    });
    let rows = Rows {
        session,
        model,
        ui,
        on_action: action_callback(ui, cx),
        now_ms: now_ms(),
        bump,
        frame,
    };
    let mut body = div()
        .id("cc-drawer-body")
        .debug_selector(|| "cc-drawer-body".to_owned())
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .p(px(BODY_PAD))
        .overflow_y_scroll()
        .track_scroll(&scroll)
        .child(rows.frame.viewport_probe());
    for (at, line) in lines.into_iter().enumerate() {
        let content = rows.render_line(line, cx);
        let mut child = div()
            .flex_none()
            .w_full()
            .mt(px(line.gap_above(at == 0)))
            .children(content);
        if matches!(line, Line::AllQuiet | Line::Loading) {
            child = child.h_full();
        }
        body = body.child(match line.key(model) {
            Some(key) => track_hover(child, key, ui).into_any_element(),
            None => child.into_any_element(),
        });
    }
    body.into_any_element()
}

/// Remembers which row the pointer is over; its buttons show only then.
fn track_hover(row: Div, key: RowKey, ui: &Entity<CenterUi>) -> impl IntoElement {
    let ui = ui.clone();
    row.id(SharedString::from(format!("cc-hover-{key:?}")))
        .on_hover(move |is_over: &bool, _, cx| {
            ui.update(cx, |ui, cx| ui.hover(&key, *is_over, cx));
        })
}

/// Runs a row's action. Stop only arms on its first click.
fn action_callback(ui: &Entity<CenterUi>, cx: &mut Context<DesktopSession>) -> ActionCallback {
    let session = cx.weak_entity();
    let ui = ui.clone();
    Rc::new(move |action, _, _, cx| {
        if let Action::Stop(thread) = &action {
            if let Some(target) = ui.update(cx, |ui, cx| ui.click_stop(thread, cx)) {
                session
                    .update(cx, |session, cx| session.stop_mission(target, cx))
                    .ok();
            }
            return;
        }
        session
            .update(cx, |session, cx| session.run_action(action, cx))
            .ok();
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use akort_ui_kit::layout::compute_layout;

    fn rect(width: f32, height: f32) -> Rect {
        drawer_rect(&compute_layout(width, height, false, false))
    }

    #[test]
    fn the_panel_fills_the_right_edge_between_header_and_status() {
        let layout = compute_layout(1512.0, 960.0, false, false);
        let rect = drawer_rect(&layout);
        assert_eq!((rect.x, rect.w), (1092.0, 420.0));
        assert_eq!(rect.y, layout.chrome.bottom());
        assert_eq!(rect.bottom(), layout.status.y);
    }

    #[test]
    fn the_width_follows_the_window() {
        assert_eq!(rect(2560.0, 1440.0).w, 480.0);
        assert_eq!(rect(900.0, 1200.0).w, 420.0);
        assert_eq!(rect(480.0, 800.0).w, 420.0);
        let narrow = rect(479.0, 800.0);
        assert_eq!((narrow.x, narrow.w), (0.0, 479.0));
    }
}
