use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, ClickEvent, Context, EntityId, FontWeight, Global,
    InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, canvas, div, px,
};

use crate::views::command_center::rows::{
    DRAWER_FULL_BELOW, DRAWER_HEADER_H, DRAWER_WIDE_WIDTH, DRAWER_WIDTH,
};
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutMode, LayoutRects};
use akort_ui_kit::perf::ease_out_quint;
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::session::{DesktopSession, ToastItem, ToastKind};

const TOAST_W: f32 = 340.0;
const TOAST_MIN_W: f32 = 240.0;
const TOAST_MARGIN: f32 = 16.0;

fn drawer_width(window_w: f32, mode: LayoutMode) -> f32 {
    if window_w < DRAWER_FULL_BELOW {
        window_w
    } else if mode == LayoutMode::Wide {
        DRAWER_WIDE_WIDTH
    } else {
        DRAWER_WIDTH
    }
}

/// Returns `(right_inset, width, overlaps_drawer)`, placing toasts left of the open drawer when free space allows.
fn toast_placement(window_w: f32, mode: LayoutMode, drawer_open: bool) -> (f32, f32, bool) {
    let max_in_window = (window_w - 2.0 * TOAST_MARGIN).max(TOAST_MIN_W);
    let default_w = TOAST_W.min(max_in_window);
    if !drawer_open {
        return (TOAST_MARGIN, default_w, false);
    }
    let drawer_w = drawer_width(window_w, mode);
    let space_left = window_w - drawer_w - 2.0 * TOAST_MARGIN;
    if space_left >= TOAST_MIN_W {
        (drawer_w + TOAST_MARGIN, TOAST_W.min(space_left), false)
    } else {
        (TOAST_MARGIN, default_w, true)
    }
}

/// The scrolled stack over the drawer, and the newest toast it has brought into view.
#[derive(Clone, Default)]
struct ToastStack {
    scroll: ScrollHandle,
    newest: Rc<Cell<u64>>,
}

#[derive(Default)]
struct ToastStacks(HashMap<EntityId, ToastStack>);

impl Global for ToastStacks {}

impl ToastStack {
    /// The stack of this session; a new one once every toast it knew has gone.
    fn of(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> Self {
        let id = cx.entity_id();
        let stack = cx.default_global::<ToastStacks>().0.entry(id).or_default();
        if session.toasts.iter().all(|t| t.id > stack.newest.get()) {
            *stack = Self::default();
        }
        stack.clone()
    }

    /// Scrolls to the newest toast, at `place` in the stack. Under the pointer it waits. Place it before the stack.
    fn follow_newest(&self, newest: u64, place: usize) -> impl IntoElement + use<> {
        let stack = self.clone();
        canvas(
            move |_, window, _| {
                let is_new = newest > stack.newest.get();
                if is_new && !stack.scroll.bounds().contains(&window.mouse_position()) {
                    stack.newest.set(newest);
                    stack.scroll.scroll_to_item(place);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size(px(0.0))
    }
}

pub(super) fn render_toasts(
    session: &DesktopSession,
    layout: &LayoutRects,
    covers: &super::Covers,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let (right_inset, width, overlaps_drawer) =
        toast_placement(layout.window.w, layout.mode, session.center.drawer_open);
    let bottom_offset = layout.status.h + 12.0;

    let mut toasts: Vec<&ToastItem> = session.toasts.iter().collect();
    let mut stack = div()
        .id("toast-stack")
        .absolute()
        .right(px(right_inset))
        .bottom(px(bottom_offset))
        .w(px(width))
        .flex()
        .flex_col()
        .items_end()
        .gap(px(8.0));
    let mut follow = None;
    if overlaps_drawer {
        // The top shows first when not all fit, and an Undo is gone after a few seconds.
        toasts.sort_by_key(|toast| (toast.undo.is_none(), Reverse(toast.id)));
        let state = ToastStack::of(session, cx);
        let newest = toasts.iter().enumerate().max_by_key(|(_, t)| t.id);
        follow = newest.map(|(place, toast)| state.follow_newest(toast.id, place));
        let max_h = (layout.status.y - layout.chrome.bottom() - DRAWER_HEADER_H - 12.0).max(0.0);
        stack = stack
            .debug_selector(|| "toast-stack".to_owned())
            .max_h(px(max_h))
            .occlude()
            .overflow_y_scroll()
            .track_scroll(&state.scroll);
    }

    for toast in toasts {
        let card = render_toast_card(toast, width, bump, covers, overlaps_drawer, cx);
        stack = stack.child(card);
    }

    div()
        .absolute()
        .inset_0()
        .children(follow)
        .child(stack)
        .into_any_element()
}

fn render_toast_card(
    toast: &ToastItem,
    width: f32,
    bump: f32,
    covers: &super::Covers,
    in_scrolled_stack: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id = toast.id;
    let (icon_name, icon_color, border_color) = match toast.kind {
        ToastKind::Info => ("circle-check", theme::ACCENT, theme::LIP.hsla()),
        ToastKind::Undo => ("rotate-ccw", theme::ACCENT, theme::LIP.hsla()),
        ToastKind::Error => (
            "circle-x",
            AgentState::Failed.color(),
            theme::DANGER.alpha(0.65),
        ),
    };

    let mut text_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, toast.title.clone())
                .font_weight(FontWeight::MEDIUM)
                .truncate(),
        );
    if let Some(detail) = &toast.detail {
        text_col = text_col.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                detail.clone(),
            )
            .truncate(),
        );
    }

    let mut actions = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(6.0));

    if toast.kind == ToastKind::Undo || toast.undo.is_some() || toast.action_label.is_some() {
        let label = toast
            .action_label
            .clone()
            .unwrap_or_else(|| SharedString::from("Undo"));
        actions = actions.child(
            div()
                .id(SharedString::from(format!("toast-action-{id}")))
                .debug_selector(move || format!("toast-action-{id}"))
                .flex()
                .items_center()
                .justify_center()
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(radius::CHIP))
                .bg(theme::TINT)
                .border_1()
                .border_color(theme::PRIMARY)
                .hover(|s| s.border_color(theme::FOCUS))
                .cursor_pointer()
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK)
                .child(label)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.trigger_toast_action(id, cx);
                })),
        );
    } else if toast.kind == ToastKind::Error
        && let Some(retry_label) = toast.retry_label.clone()
    {
        actions = actions.child(
            components::secondary_button(
                SharedString::from(format!("toast-retry-{id}")),
                retry_label,
            )
            .h(px(24.0))
            .px(px(8.0))
            .border_color(theme::RECONNECT)
            .text_color(theme::RECONNECT)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                s.trigger_toast_action(id, cx);
            })),
        );
    }

    actions = actions.child(
        div()
            .id(SharedString::from(format!("toast-dismiss-{id}")))
            .debug_selector(move || format!("toast-dismiss-{id}"))
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.0))
            .rounded(px(radius::CHIP))
            .hover(|s| s.bg(theme::HIGHLIGHT))
            .cursor_pointer()
            .tooltip(components::text_tooltip("Dismiss"))
            .child(components::icon("x", 12.0, theme::MUTED))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                s.dismiss_toast(id, cx);
            })),
    );

    let card = components::l5_surface()
        .id(SharedString::from(format!("toast-card-{id}")))
        .debug_selector(move || format!("toast-card-{id}"))
        .flex_none()
        .w(px(width))
        // The scrolled stack blocks the mouse itself and must get the wheel over its cards.
        .when(!in_scrolled_stack, |card| card.occlude())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(12.0))
        .py(px(9.0))
        .bg(if toast.kind == ToastKind::Error {
            theme::STATUS_RED
        } else {
            theme::MENU
        })
        .border_color(border_color)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_hover(cx.listener(move |s, is_hovered: &bool, _, cx| {
            s.set_toast_hovered(id, *is_hovered, cx);
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .flex_1()
                .min_w_0()
                .child(components::icon(icon_name, 14.0, icon_color))
                .child(text_col),
        )
        .child(actions)
        .child(covers.probe());

    if cx.reduce_motion() {
        card.into_any_element()
    } else {
        card.with_animation(
            SharedString::from(format!("toast-enter-{id}")),
            Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint),
            |el, delta| el.opacity(0.2 + 0.8 * delta).ml(px((1.0 - delta) * 10.0)),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toasts_shift_left_of_open_drawer_by_free_space() {
        assert_eq!(
            toast_placement(1512.0, LayoutMode::Laptop, false),
            (TOAST_MARGIN, TOAST_W, false)
        );
        let (right, width, overlaps) = toast_placement(1512.0, LayoutMode::Laptop, true);
        assert_eq!(
            (right, width, overlaps),
            (DRAWER_WIDTH + TOAST_MARGIN, TOAST_W, false)
        );
        assert!(1512.0 - right <= 1512.0 - DRAWER_WIDTH - TOAST_MARGIN);

        let (right, width, overlaps) = toast_placement(2400.0, LayoutMode::Wide, true);
        assert_eq!(
            (right, width, overlaps),
            (DRAWER_WIDE_WIDTH + TOAST_MARGIN, TOAST_W, false)
        );
        assert!(2400.0 - right <= 2400.0 - DRAWER_WIDE_WIDTH - TOAST_MARGIN);

        let (right, width, overlaps) = toast_placement(720.0, LayoutMode::Portrait, true);
        assert_eq!(
            (right, width, overlaps),
            (
                DRAWER_WIDTH + TOAST_MARGIN,
                720.0 - DRAWER_WIDTH - 2.0 * TOAST_MARGIN,
                false
            )
        );
        assert!(720.0 - right <= 720.0 - DRAWER_WIDTH - TOAST_MARGIN);
    }

    #[test]
    fn toasts_overlap_drawer_at_right_edge_when_free_space_is_too_small() {
        let (right, width, overlaps) = toast_placement(480.0, LayoutMode::Portrait, true);
        let drawer_x = 480.0 - DRAWER_WIDTH;
        let toast_right = 480.0 - right;
        let toast_left = toast_right - width;
        assert_eq!((right, width, overlaps), (TOAST_MARGIN, TOAST_W, true));
        assert!(toast_left >= TOAST_MARGIN && toast_right <= 480.0 - TOAST_MARGIN);
        assert!(toast_right > drawer_x);

        let (right, width, overlaps) = toast_placement(420.0, LayoutMode::Portrait, true);
        let toast_right = 420.0 - right;
        let toast_left = toast_right - width;
        assert_eq!((right, width, overlaps), (TOAST_MARGIN, TOAST_W, true));
        assert!(toast_left >= TOAST_MARGIN && toast_right <= 420.0 - TOAST_MARGIN);
        assert!(toast_right > 0.0);
    }
}
