use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, ClickEvent, Context, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::perf::ease_out_quint;
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::session::{DesktopSession, ToastItem, ToastKind};

const TOAST_W: f32 = 340.0;

pub(super) fn render_toasts(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let width = TOAST_W.min((layout.window.w - 32.0).max(240.0));
    let bottom_offset = layout.status.h + 12.0;

    let mut stack = div()
        .absolute()
        .right(px(16.0))
        .bottom(px(bottom_offset))
        .w(px(width))
        .flex()
        .flex_col()
        .items_end()
        .gap(px(8.0));

    for toast in &session.toasts {
        stack = stack.child(render_toast_card(toast, width, bump, cx));
    }

    stack.into_any_element()
}

fn render_toast_card(
    toast: &ToastItem,
    width: f32,
    bump: f32,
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
        .w(px(width))
        .occlude()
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
        .child(actions);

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
