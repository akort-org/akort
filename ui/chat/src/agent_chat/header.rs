//! Agent chat header, stop control and route label.

use gpui::{Div, Stateful};

use super::*;
use akort_ui_kit::theme::radius;
use akort_ui_session::providers::provider_title;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopButtonSpec {
    pub(crate) icon: &'static str,
    pub(crate) label: &'static str,
    pub(crate) action: AgentAction,
}

impl StopButtonSpec {
    pub(crate) fn is_resume(self) -> bool {
        self.icon == "play"
    }
}

pub(super) fn stop_spec_with_paused(
    agent: Option<&v1::Agent>,
    watcher_paused: bool,
) -> StopButtonSpec {
    match operational_stop_kind(agent) {
        OperationalStopKind::Watcher => {
            if watcher_paused {
                StopButtonSpec {
                    icon: "play",
                    label: "Resume",
                    action: AgentAction::StopAgentOrSubtree,
                }
            } else {
                StopButtonSpec {
                    icon: "pause",
                    label: "Pause",
                    action: AgentAction::StopAgentOrSubtree,
                }
            }
        }
        OperationalStopKind::Subtree => StopButtonSpec {
            icon: "square",
            label: "Stop subtree",
            action: AgentAction::StopAgentOrSubtree,
        },
        OperationalStopKind::SingleAgent => StopButtonSpec {
            icon: "square",
            label: "Stop",
            action: AgentAction::StopAgentOrSubtree,
        },
    }
}

#[cfg(test)]
pub(crate) fn stop_spec(agent: Option<&v1::Agent>) -> StopButtonSpec {
    stop_spec_with_paused(
        agent,
        agent.is_some_and(akort_ui_session::session::is_watcher_paused),
    )
}

pub(crate) fn stop_spec_for_session(session: &DesktopSession, agent_id: &str) -> StopButtonSpec {
    stop_spec_with_paused(
        session.agent(agent_id),
        session.is_watcher_agent_paused(agent_id),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HeaderNavVisibility {
    pub(super) show_back_to_tree: bool,
    pub(super) show_pop_out: bool,
    pub(super) show_return_to_main: bool,
}

pub(super) fn header_nav_visibility(presentation: AgentPresentation) -> HeaderNavVisibility {
    match presentation {
        AgentPresentation::Inline => HeaderNavVisibility {
            show_back_to_tree: true,
            show_pop_out: true,
            show_return_to_main: false,
        },
        AgentPresentation::Detached => HeaderNavVisibility {
            show_back_to_tree: false,
            show_pop_out: false,
            show_return_to_main: false,
        },
    }
}

fn header_button(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    bump: f32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .whitespace_nowrap()
        .gap(px(6.0))
        .h(px(26.0))
        .px(px(8.0))
        .rounded(px(radius::BTN))
        .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::MUTED)
        .cursor_pointer()
        .child(components::icon(icon, 13.0, theme::MUTED))
        .child(label)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_header(
    target: &AgentTarget,
    presentation: AgentPresentation,
    role_key: &str,
    title: &str,
    state: AgentState,
    reconnecting: Option<Option<u32>>,
    route_pill: Option<String>,
    stop_spec: StopButtonSpec,
    compact: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let header_h = if compact {
        34.0
    } else {
        akort_ui_kit::layout::PANEL_TOOLBAR_H
    };
    let nav = header_nav_visibility(presentation);
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .gap(px(if compact { 6.0 } else { 8.0 }));

    if nav.show_back_to_tree {
        left = left
            .child(
                header_button("agent-chat-back", "arrow-left", "Tree", bump)
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.back_to_tree(cx))),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(1.0))
                    .h(px(16.0))
                    .bg(theme::hairline_rgba()),
            );
    }

    left = left
        .child(components::role_tile(role_key))
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, title.to_owned())
                .font_weight(FontWeight::MEDIUM)
                .min_w_0()
                .truncate(),
        )
        .child(components::status_badge(state));

    if let Some(attempt) = reconnecting {
        left = left.child(components::reconnecting_badge(attempt));
    }

    if let Some(route) = route_pill {
        let route_agent_id = target.agent_id.clone();
        left = left.child(
            div()
                .id("agent-chat-header-route-pill")
                .min_w_0()
                .flex_shrink(1.0)
                .overflow_hidden()
                .flex()
                .items_center()
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(radius::BTN))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .tooltip(components::tooltip_with_shortcut(
                    "Switch model / Context handoff",
                    shortcuts::chord("M"),
                ))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, route)
                        .min_w_0()
                        .truncate(),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_route_picker_for(Some(route_agent_id.clone()), cx);
                })),
        );
    }

    let mut right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0));

    if nav.show_pop_out {
        let popout_target = target.clone();
        right = right.child(
            header_button("agent-chat-popout", "external-link", "Pop out", bump).on_click(
                cx.listener(move |s, _: &ClickEvent, window, cx| {
                    s.dispatch_agent_action(
                        popout_target.clone(),
                        AgentAction::PopOutWindow,
                        window,
                        cx,
                    );
                }),
            ),
        );
    }

    let stop_target = target.clone();
    let header_stop_btn = header_button(
        "agent-chat-header-stop",
        stop_spec.icon,
        stop_spec.label,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
        s.dispatch_agent_action(stop_target.clone(), stop_spec.action, window, cx);
    }));
    right = right.child(header_stop_btn);

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .w_full()
        .h(px(header_h))
        .px(px(if compact { 10.0 } else { 14.0 }))
        .gap(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::hairline_rgba())
        .child(left)
        .child(right)
        .into_any_element()
}

pub(super) fn agent_route_pill_in_snapshot(
    snapshot: &StoreSnapshot,
    agent: Option<&v1::Agent>,
    agent_id: &str,
    mission_id: &str,
) -> Option<String> {
    let pin = agent
        .and_then(|a| a.pin_ref.as_ref())
        .and_then(|r| snapshot.pins.get(&r.id))
        .or_else(|| snapshot.pins.get(agent_id))
        .or_else(|| snapshot.pins.values().find(|p| p.agent_id == agent_id));

    if let Some(pin) = pin {
        return format_route_and_account(snapshot, pin.route.as_ref(), &pin.account_key);
    }

    if let Some(event) = snapshot
        .route_events
        .values()
        .filter(|e| e.agent_id == agent_id)
        .max_by_key(|e| e.pin_generation)
    {
        return format_route_and_account(snapshot, event.to_route.as_ref(), &event.to_account_key);
    }

    let role_key = agent.map(|a| a.role_key.as_str()).unwrap_or("");
    let policy = snapshot
        .policies
        .values()
        .find(|p| matches!(&p.scope, Some(v1::fallback_policy::Scope::MissionId(m)) if m == mission_id))
        .or_else(|| {
            snapshot
                .policies
                .values()
                .find(|p| matches!(&p.scope, Some(v1::fallback_policy::Scope::RoleKey(r)) if r == role_key))
        });

    policy.and_then(|p| format_route_and_account(snapshot, p.primary.as_ref(), ""))
}

fn format_route_and_account(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
    account_key: &str,
) -> Option<String> {
    let model = route.and_then(|r| route_model_label(snapshot, r));
    let account = if account_key.is_empty() {
        None
    } else {
        Some(
            snapshot
                .accounts
                .get(account_key)
                .map(|a| a.label.clone())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| account_key.to_owned()),
        )
    };
    match (model, account) {
        (Some(m), Some(a)) => Some(format!("{m} · {a}")),
        (Some(m), None) => Some(m),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// The registry's name for the route's model, else its raw key; a route without a model is named by its harness.
pub(super) fn route_model_label(
    snapshot: &StoreSnapshot,
    route: &v1::RouteTarget,
) -> Option<String> {
    let model_id = format!("{}/{}", route.harness_key, route.model_key);
    let row = snapshot.models.get(&model_id).or_else(|| {
        let mut models = snapshot.models.values();
        models.find(|m| m.harness_key == route.harness_key && m.model_key == route.model_key)
    });
    row.map(|m| m.label.clone())
        .filter(|label| !label.is_empty())
        .or_else(|| (!route.model_key.is_empty()).then(|| route.model_key.clone()))
        .or_else(|| {
            (!route.harness_key.is_empty()).then(|| harness_display(snapshot, &route.harness_key))
        })
}

/// The registry row's own label (a custom agent has only that), else the host's name for the provider.
#[doc(hidden)]
pub fn harness_display(snapshot: &StoreSnapshot, key: &str) -> String {
    let row = snapshot.harnesses.get(key);
    row.map(|h| h.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| provider_title(snapshot, key))
}
