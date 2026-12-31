use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, AvailableSpace, ClickEvent, Context, EntityId,
    FontWeight, Global, HoverListenerMode, InteractiveElement, IntoElement, MouseButton,
    MouseExitEvent, MouseMoveEvent, ParentElement, Pixels, PlatformInput, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, canvas, div, point, px, size,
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
const TOAST_GAP: f32 = 8.0;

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

/// The scrolled stack over the drawer as it was last drawn.
#[derive(Default)]
struct ToastStack {
    scroll: ScrollHandle,
    /// The newest toast it has brought into view.
    newest: u64,
    order: Vec<u64>,
}

#[derive(Default)]
struct ToastStacks(HashMap<EntityId, ToastStack>);

impl Global for ToastStacks {}

/// What changed in a stack under the pointer since it was last drawn.
struct StackChange {
    scroll: ScrollHandle,
    added: Vec<u64>,
    /// Height of the cards above the pointer that left.
    removed: Pixels,
}

impl ToastStack {
    /// Sorts `toasts` for display. Under the pointer the cards keep their order, with new ones on top.
    fn arrange(&mut self, toasts: &mut [&ToastItem], is_hovered: bool) -> Option<StackChange> {
        if toasts.iter().all(|t| t.id > self.newest) {
            *self = Self::default();
        }
        let before = std::mem::take(&mut self.order);
        let place = |id: u64| before.iter().position(|known| *known == id);
        let is_held = is_hovered && !before.is_empty();
        if is_held {
            toasts.sort_by_key(|t| (place(t.id).map_or(0, |at| at + 1), Reverse(t.id)));
        } else {
            // The top shows first when not all fit, and an Undo is gone after a few seconds.
            toasts.sort_by_key(|t| (t.undo.is_none(), Reverse(t.id)));
            let newest = toasts.iter().enumerate().max_by_key(|(_, t)| t.id);
            if let Some((at, toast)) = newest.filter(|(_, t)| t.id > self.newest) {
                self.newest = toast.id;
                self.scroll.scroll_to_item(at);
            }
        }
        self.order = toasts.iter().map(|t| t.id).collect();
        let added: Vec<u64> = self
            .order
            .iter()
            .copied()
            .filter(|id| place(*id).is_none())
            .collect();
        if !is_held || added.is_empty() {
            return None;
        }
        let under_pointer = toasts.iter().find(|t| t.hovered).and_then(|t| place(t.id));
        let above = before[..under_pointer.unwrap_or(0)].iter().enumerate();
        let gone = above.filter(|(_, id)| !self.order.contains(id));
        let gone = gone.filter_map(|(at, _)| self.scroll.bounds_for_item(at));
        Some(StackChange {
            scroll: self.scroll.clone(),
            added,
            removed: gone.fold(px(0.0), |sum, card| sum + card.size.height + px(TOAST_GAP)),
        })
    }
}

impl StackChange {
    /// Scrolls by what was added above the pointer, so that its card stays where it is. Place it before the stack.
    fn keep_place(self, mut added: Vec<AnyElement>) -> impl IntoElement {
        canvas(
            move |_, window, cx| {
                let free = size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
                let added = added.iter_mut().fold(px(0.0), |sum, card| {
                    sum + card.layout_as_root(free, window, cx).height + px(TOAST_GAP)
                });
                // A stack that is not full yet grows upwards; it limits the offset to its end by itself.
                let mut offset = self.scroll.offset();
                offset.y += self.removed - added;
                self.scroll.set_offset(offset);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size(px(0.0))
    }
}

/// Moves the pointer out when it leaves the window; gpui keeps its last place, where the next frame would find it again.
fn pointer_exit() -> impl IntoElement {
    canvas(
        |_, _, _| {},
        |_, _, window, _| {
            window.on_mouse_event(|event: &MouseExitEvent, phase, window, cx| {
                if phase.bubble() && event.pressed_button.is_none() {
                    window.defer(cx, |window, cx| {
                        let outside = MouseMoveEvent {
                            position: point(px(-1.0), px(-1.0)),
                            ..Default::default()
                        };
                        window.dispatch_event(PlatformInput::MouseMove(outside), cx);
                    });
                }
            });
        },
    )
    .absolute()
    .size(px(0.0))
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
        .gap(px(TOAST_GAP))
        .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
        .on_hover(cx.listener(|s, is_hovered: &bool, _, cx| {
            s.set_toast_stack_hovered(*is_hovered, cx);
        }));
    let session_id = cx.entity_id();
    let stacks = &mut cx.default_global::<ToastStacks>().0;
    let mut keep_place = None;
    if overlaps_drawer {
        let state = stacks.entry(session_id).or_default();
        let change = state.arrange(&mut toasts, session.is_toast_stack_hovered());
        let max_h = (layout.status.y - layout.chrome.bottom() - DRAWER_HEADER_H - 12.0).max(0.0);
        stack = stack
            .debug_selector(|| "toast-stack".to_owned())
            .max_h(px(max_h))
            .occlude()
            .overflow_y_scroll()
            .track_scroll(&state.scroll);
        keep_place = change.map(|change| {
            let added = toasts.iter().filter(|t| change.added.contains(&t.id));
            let added = added.map(|t| render_toast_card(t, width, bump, covers, true, cx));
            let added = added.collect();
            change.keep_place(added)
        });
    } else {
        stacks.remove(&session_id);
    }

    for toast in toasts {
        let card = render_toast_card(toast, width, bump, covers, overlaps_drawer, cx);
        stack = stack.child(card);
    }

    div()
        .absolute()
        .inset_0()
        .child(pointer_exit())
        .children(keep_place)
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
