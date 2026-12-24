//! Agent context menu: item model, keyboard handling and surface.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, StatefulInteractiveElement, Styled, Window, WindowId,
    div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::surface::placed;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::session::{
    AgentAction, DesktopSession, OperationalStopKind, operational_stop_kind,
};

use super::{MENU_H, context_menu_visible_in_window, menu_rect};

pub(super) fn step_context_menu_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let clamped = current.min(len - 1);
    if delta < 0 {
        if clamped == 0 { len - 1 } else { clamped - 1 }
    } else {
        (clamped + 1) % len
    }
}

/// Handles Up/Down/Enter for an open main-window context menu; returns `false` for all other keys.
pub fn handle_context_menu_key(
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) -> bool {
    handle_context_menu_key_for_window(session, event, true, window, cx)
}

/// Handles Up/Down/Enter only when the open context menu belongs to `window`.
pub fn handle_context_menu_key_for_window(
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    is_main_window: bool,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) -> bool {
    if !session
        .context_menu
        .as_ref()
        .is_some_and(|m| m.matches_window(window.window_handle().window_id(), is_main_window))
    {
        return false;
    }
    let ks = &event.keystroke;
    if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
        return false;
    }
    let count = AgentAction::ALL.len();
    match ks.key.as_str() {
        "up" => {
            if let Some(menu) = &mut session.context_menu {
                menu.selected_index = step_context_menu_index(menu.selected_index, -1, count);
            }
            cx.notify();
            true
        }
        "down" => {
            if let Some(menu) = &mut session.context_menu {
                menu.selected_index = step_context_menu_index(menu.selected_index, 1, count);
            }
            cx.notify();
            true
        }
        "enter" => {
            let Some(menu) = session.context_menu.take() else {
                return false;
            };
            let selected = menu.selected_index.min(count - 1);
            let action = AgentAction::ALL[selected];
            let target = menu
                .target
                .or_else(|| session.resolve_agent_target(&menu.agent_id));
            if let Some(target) = target {
                session.dispatch_agent_action(target, action, window, cx);
            } else {
                cx.notify();
            }
            true
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ContextMenuItemSpec {
    pub(super) action: AgentAction,
    pub(super) id: &'static str,
    pub(super) icon: &'static str,
    pub(super) label: &'static str,
    pub(super) shortcut: Option<&'static str>,
    pub(super) destructive: bool,
}

pub(super) fn context_menu_specs(
    is_pinned: bool,
    can_pin: bool,
    stop_kind: OperationalStopKind,
    watcher_paused: bool,
    selected_index: usize,
) -> Vec<ContextMenuItemSpec> {
    let selected = selected_index.min(AgentAction::ALL.len() - 1);
    AgentAction::ALL
        .into_iter()
        .enumerate()
        .map(|(idx, action)| {
            let (id, icon, label, destructive) = match action {
                AgentAction::OpenInline => {
                    ("ctx-open-inline", "message-square", action.label(), false)
                }
                AgentAction::PopOutWindow => {
                    ("ctx-pop-out", "external-link", action.label(), false)
                }
                AgentAction::PinToGrid => (
                    "ctx-pin-grid",
                    "pin",
                    if is_pinned {
                        "Unpin from Grid"
                    } else {
                        action.label()
                    },
                    false,
                ),
                AgentAction::SteerNow => ("ctx-steer-now", "zap", action.label(), false),
                AgentAction::SwitchModel => (
                    "ctx-switch-model",
                    "arrow-left-right",
                    action.label(),
                    false,
                ),
                AgentAction::FocusSubtree => ("ctx-focus-subtree", "focus", action.label(), false),
                AgentAction::ViewDetailsAndLogs => ("ctx-view-logs", "logs", action.label(), false),
                AgentAction::CopyThreadLink => ("ctx-copy-link", "link", action.label(), false),
                AgentAction::RestartFresh => ("ctx-restart", "rotate-ccw", action.label(), true),
                AgentAction::StopAgentOrSubtree => {
                    let (icon, label, destructive) = match stop_kind {
                        OperationalStopKind::Watcher if watcher_paused => {
                            ("play", "Resume watcher", false)
                        }
                        OperationalStopKind::Watcher => ("pause", "Pause watcher", true),
                        OperationalStopKind::Subtree => ("square", "Stop subtree", true),
                        OperationalStopKind::SingleAgent => ("square", "Stop agent", true),
                    };
                    ("ctx-stop-agent", icon, label, destructive)
                }
            };
            let shortcut = if action == AgentAction::PinToGrid && !is_pinned && !can_pin {
                Some("4/4")
            } else if idx == selected {
                Some("↵")
            } else {
                None
            };
            ContextMenuItemSpec {
                action,
                id,
                icon,
                label,
                shortcut,
                destructive,
            }
        })
        .collect()
}

fn menu_item(spec: &ContextMenuItemSpec, focused: bool, bump: f32) -> gpui::Stateful<Div> {
    let text_color = if spec.destructive {
        theme::DANGER
    } else if focused {
        theme::INK
    } else {
        theme::BODY
    };
    let icon_color = if spec.destructive {
        theme::DANGER
    } else if focused {
        theme::INK
    } else {
        theme::MUTED
    };
    let hover_bg = if spec.destructive {
        theme::STATUS_RED.alpha(0.65)
    } else {
        theme::HIGHLIGHT.hsla()
    };
    let mut row = div()
        .id(spec.id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(radius::BTN))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(spec.icon, 14.0, icon_color))
                .child(
                    components::text(theme::size::NODE_TITLE + bump, text_color, spec.label)
                        .font_weight(FontWeight::MEDIUM),
                ),
        );
    if focused {
        row = row.bg(if spec.destructive {
            theme::STATUS_RED.alpha(0.65)
        } else {
            theme::RAISED.hsla()
        });
    }
    if let Some(key) = spec.shortcut {
        row = row.child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                if spec.destructive {
                    theme::DANGER
                } else {
                    theme::MUTED
                },
                key,
            )
            .font_weight(FontWeight::MEDIUM),
        );
    }
    row
}

fn menu_divider() -> Div {
    div().py(px(4.0)).child(
        div()
            .w_full()
            .h(px(1.0))
            .flex_none()
            .bg(theme::hairline_rgba()),
    )
}

pub(super) fn render_context_menu(
    session: &DesktopSession,
    layout: &LayoutRects,
    menu: &akort_ui_session::session::ContextMenuState,
    window_id: Option<WindowId>,
    is_main_window: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let rect = menu_rect(layout, menu.position, MENU_H);
    let target_agent_id = menu
        .target
        .as_ref()
        .map_or(menu.agent_id.as_str(), |t| t.agent_id.as_str());
    let is_pinned = session.is_pinned_to_grid(target_agent_id);
    let can_pin = session.can_pin_to_grid();
    let stop_kind = operational_stop_kind(session.agent(target_agent_id));
    let watcher_paused = session.is_watcher_agent_paused(target_agent_id);
    let selected_index = menu.selected_index.min(AgentAction::ALL.len() - 1);
    let specs = context_menu_specs(
        is_pinned,
        can_pin,
        stop_kind,
        watcher_paused,
        selected_index,
    );

    let mut content = div().flex().flex_col().p(px(6.0));
    let mut emitted_destructive_divider = false;

    for (idx, spec) in specs.iter().enumerate() {
        if spec.action.is_destructive() && !emitted_destructive_divider {
            emitted_destructive_divider = true;
            content = content.child(menu_divider());
        }
        let action = spec.action;
        let menu_target = menu.target.clone();
        let agent_id = menu.agent_id.clone();
        content = content.child(
            menu_item(spec, idx == selected_index, bump)
                .on_hover(cx.listener(move |s, is_hovered: &bool, _, cx| {
                    if *is_hovered
                        && let Some(menu) = &mut s.context_menu
                        && context_menu_visible_in_window(menu, window_id, is_main_window)
                        && menu.selected_index != idx
                    {
                        menu.selected_index = idx;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    let target = menu_target
                        .clone()
                        .or_else(|| s.resolve_agent_target(&agent_id));
                    if s.context_menu.as_ref().is_some_and(|m| {
                        context_menu_visible_in_window(m, window_id, is_main_window)
                    }) {
                        s.context_menu = None;
                    }
                    if let Some(target) = target {
                        s.dispatch_agent_action(target, action, window, cx);
                    } else {
                        cx.notify();
                    }
                })),
        );
    }

    placed(rect)
        .id("context-menu-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(
            components::l5_surface()
                .flex()
                .flex_col()
                .size_full()
                .overflow_hidden()
                .child(content),
        )
        .into_any_element()
}
