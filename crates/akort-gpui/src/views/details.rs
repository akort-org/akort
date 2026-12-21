//! Details: Resources, Ownership, Contracts, Stages, Route, Watcher and virtualized Log, scoped to the selected agent.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FollowMode, FontWeight, Global, InteractiveElement,
    IntoElement, ListAlignment, ListState, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Subscription, div, list, px,
};

use crate::components;
use crate::layout::{LayoutRects, PANEL_TOOLBAR_H};
use crate::session::{
    AgentTarget, DesktopSession, DetailsSubView, PanelTab, is_watcher_paused,
    resolve_agent_route_view,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::design_inspector;

const SUB_VIEWS: [(DetailsSubView, &str, &str); 6] = [
    (DetailsSubView::Resources, "cpu", "Resources"),
    (DetailsSubView::Ownership, "shield-check", "Ownership"),
    (DetailsSubView::Contracts, "file-text", "Contracts"),
    (DetailsSubView::Stages, "list-checks", "Stages"),
    (DetailsSubView::Watcher, "radar", "Watcher"),
    (DetailsSubView::Log, "logs", "Log"),
];

const LOG_FIND_INPUT_KEY: &str = "details-log-find";

struct DetailsUiState {
    gpu_acquired: bool,
    compile_released: bool,
    files_granted: bool,
    escalation_acknowledged: bool,
    route_tab_active: bool,
    design_tab_active: bool,
    last_details_sub_view: DetailsSubView,
    log_find_open: bool,
    log_follow: bool,
    log_find_sub: Option<Subscription>,
    log_list_state: Option<ListState>,
    log_list_stream_key: String,
    log_list_count: usize,
}

impl Default for DetailsUiState {
    fn default() -> Self {
        Self {
            gpu_acquired: false,
            compile_released: false,
            files_granted: false,
            escalation_acknowledged: false,
            route_tab_active: false,
            design_tab_active: false,
            last_details_sub_view: DetailsSubView::Resources,
            log_find_open: false,
            log_follow: true,
            log_find_sub: None,
            log_list_state: None,
            log_list_stream_key: String::new(),
            log_list_count: 0,
        }
    }
}

impl Global for DetailsUiState {}

fn ensure_log_find_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let input = text_input::input_for(
        LOG_FIND_INPUT_KEY,
        TextInputConfig::single_line("Filter logs…"),
        cx,
    );
    let subscribed = cx
        .try_global::<DetailsUiState>()
        .is_some_and(|s| s.log_find_sub.is_some());
    if !subscribed {
        let sub = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                cx.notify();
            }
        });
        cx.default_global::<DetailsUiState>().log_find_sub = Some(sub);
    }
    input
}

/// Opens Design Inspector inside Details, optionally targeting a specific plan node.
pub fn open_design_inspector(
    session: &mut DesktopSession,
    node_id: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    if node_id.is_some() {
        design_inspector::state::select_node(node_id, cx);
    }
    {
        let ui = cx.default_global::<DetailsUiState>();
        ui.last_details_sub_view = session.active_details;
        ui.design_tab_active = true;
        ui.route_tab_active = false;
    }
    session.set_tab(PanelTab::Details, cx);
    cx.notify();
}

/// Opens Design Inspector inside Details for a standalone `.akdesign` or `.fig` source with an optional target scope.
pub fn open_design_inspector_akdesign_with_target(
    session: &mut DesktopSession,
    source: design_inspector::akdesign::AkDesignSource,
    target: Option<v1::Target>,
    cx: &mut Context<DesktopSession>,
) {
    design_inspector::akdesign::open_akdesign_source_with_target(session, source, target, cx);
    {
        let ui = cx.default_global::<DetailsUiState>();
        ui.last_details_sub_view = session.active_details;
        ui.design_tab_active = true;
        ui.route_tab_active = false;
    }
    session.set_tab(PanelTab::Details, cx);
    cx.notify();
}

/// Opens Design Inspector inside Details for a standalone `.akdesign` or `.fig` source.
pub fn open_design_inspector_akdesign(
    session: &mut DesktopSession,
    source: design_inspector::akdesign::AkDesignSource,
    cx: &mut Context<DesktopSession>,
) {
    open_design_inspector_akdesign_with_target(session, source, None, cx);
}

/// Fills `layout.panel` (36px switcher toolbar + selected-agent scope strip + active Details sub-view).
pub fn render_details(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let active = session.active_details;

    let (route_tab_active, design_tab_active) = {
        let ui = cx.default_global::<DetailsUiState>();
        if ui.last_details_sub_view != active {
            ui.last_details_sub_view = active;
            ui.route_tab_active = false;
            ui.design_tab_active = false;
        }
        (ui.route_tab_active, ui.design_tab_active)
    };

    let selected_agent_id = session.composer_target_agent_id();

    let mut tab_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .children(SUB_VIEWS.into_iter().map(|(sub, icon_name, label)| {
            let is_active = !route_tab_active && !design_tab_active && active == sub;
            let chip = div()
                .id(SharedString::from(format!("details-tab-{label}")))
                .font_family(theme::FONT_SANS)
                .text_size(px(theme::size::CHROME_SMALL))
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .h(px(24.0))
                .px(px(10.0))
                .rounded_full()
                .border_1()
                .cursor_pointer()
                .font_weight(if is_active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .child(components::icon(
                    icon_name,
                    12.0,
                    if is_active { theme::INK } else { theme::MUTED },
                ))
                .child(label)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DetailsUiState>();
                    ui.route_tab_active = false;
                    ui.design_tab_active = false;
                    ui.last_details_sub_view = sub;
                    s.active_details = sub;
                    cx.notify();
                }));
            if is_active {
                chip.bg(theme::TINT)
                    .border_color(theme::PRIMARY)
                    .text_color(theme::INK)
            } else {
                chip.bg(theme::PANEL)
                    .border_color(theme::CARD_EDGE)
                    .text_color(theme::MUTED)
            }
        }));

    let route_chip = div()
        .id("details-tab-Route")
        .font_family(theme::FONT_SANS)
        .text_size(px(theme::size::CHROME_SMALL))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .border_1()
        .cursor_pointer()
        .font_weight(if route_tab_active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .child(components::icon(
            "arrow-left-right",
            12.0,
            if route_tab_active {
                theme::INK
            } else {
                theme::MUTED
            },
        ))
        .child("Route")
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<DetailsUiState>();
            ui.route_tab_active = true;
            ui.design_tab_active = false;
            cx.notify();
        }));
    let route_chip = if route_tab_active {
        route_chip
            .bg(theme::TINT)
            .border_color(theme::PRIMARY)
            .text_color(theme::INK)
    } else {
        route_chip
            .bg(theme::PANEL)
            .border_color(theme::CARD_EDGE)
            .text_color(theme::MUTED)
    };
    tab_bar = tab_bar.child(route_chip);

    let design_gate_count = session.snapshot.design_gates.len();
    let design_label = if design_gate_count > 0 {
        format!("Design ({design_gate_count})")
    } else {
        "Design".to_owned()
    };
    let design_chip = div()
        .id("details-tab-Design")
        .debug_selector(|| "design-tab-Design".to_owned())
        .font_family(theme::FONT_SANS)
        .text_size(px(theme::size::CHROME_SMALL))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .border_1()
        .cursor_pointer()
        .font_weight(if design_tab_active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .child(components::icon(
            "drafting-compass",
            12.0,
            if design_tab_active {
                theme::INK
            } else {
                theme::MUTED
            },
        ))
        .child(design_label)
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<DetailsUiState>();
            ui.design_tab_active = true;
            ui.route_tab_active = false;
            cx.notify();
        }));
    let design_chip = if design_tab_active {
        design_chip
            .bg(theme::TINT)
            .border_color(theme::PRIMARY)
            .text_color(theme::INK)
    } else {
        design_chip
            .bg(theme::PANEL)
            .border_color(theme::CARD_EDGE)
            .text_color(theme::MUTED)
    };
    tab_bar = tab_bar.child(design_chip);

    let toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(PANEL_TOOLBAR_H))
        .px(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::BG)
        .child(tab_bar)
        .child(
            components::secondary_button("details-close", "Close")
                .h(px(28.0))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.set_tab(PanelTab::Tree, cx);
                })),
        );

    let scope_header = render_selected_agent_header(session, selected_agent_id.as_deref(), bump);

    let body = if design_tab_active {
        design_inspector::render_design_inspector_body(session, bump, cx)
    } else if route_tab_active {
        render_route(session, selected_agent_id.as_deref(), bump, cx)
    } else {
        match active {
            DetailsSubView::Resources => render_resources(bump, cx),
            DetailsSubView::Ownership => render_ownership(bump, cx),
            DetailsSubView::Contracts => render_contracts(session, bump, cx),
            DetailsSubView::Stages => {
                render_stages(session, selected_agent_id.as_deref(), bump, cx)
            }
            DetailsSubView::Watcher => render_watcher(session, bump, cx),
            DetailsSubView::Log => render_log(session, bump, cx),
        }
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(scope_header)
        .child(body)
        .into_any_element()
}

fn render_selected_agent_header(
    session: &DesktopSession,
    selected_agent_id: Option<&str>,
    bump: f32,
) -> gpui::Div {
    let agent = selected_agent_id.and_then(|id| session.agent(id));
    let title = agent
        .map(|a| a.title.clone())
        .or_else(|| selected_agent_id.map(str::to_owned))
        .unwrap_or_else(|| "No agent selected".to_owned());
    let role_key = agent.map_or("coordinator", |a| a.role_key.as_str());
    let state = agent.and_then(DesktopSession::agent_state);
    let route_pill =
        selected_agent_id.map(|id| resolve_agent_route_view(&session.snapshot, id).display_pill);

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(components::icon(
            theme::role_icon_name(role_key),
            13.0,
            theme::MUTED,
        ))
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, title)
                .font_weight(FontWeight::MEDIUM),
        );
    if let Some(st) = state {
        left = left.child(components::status_badge(st));
    }

    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(30.0))
        .px(px(14.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left);
    if let Some(pill) = route_pill {
        row = row.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            pill,
        ));
    }
    row
}

fn render_route(
    session: &DesktopSession,
    selected_agent_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(agent_id) = selected_agent_id else {
        return div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(components::metadata(
                theme::size::CHROME + bump,
                "Select an agent to inspect its active model route and context handoff history.",
            ))
            .into_any_element();
    };

    let route = resolve_agent_route_view(&session.snapshot, agent_id);
    let agent_title = session
        .agent(agent_id)
        .map_or_else(|| agent_id.to_owned(), |a| a.title.clone());

    let change_id = agent_id.to_owned();
    let mut header_actions = div().flex().flex_row().items_center().gap(px(6.0));
    if route.can_switch_back {
        let fb_id = agent_id.to_owned();
        header_actions = header_actions.child(
            components::secondary_button("details-route-failback", "Switch back")
                .h(px(26.0))
                .gap(px(5.0))
                .child(components::icon("rotate-ccw", 12.0, theme::ACCENT))
                .tooltip(components::text_tooltip(
                    "Switch agent back to its primary route",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.failback_agent(&fb_id, cx);
                })),
        );
    }
    header_actions = header_actions.child(
        components::primary_button("details-route-change", "Change route")
            .h(px(26.0))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.open_route_picker_for(Some(change_id.clone()), cx);
            })),
    );

    let mut active_route_card = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label(format!(
                    "ACTIVE ROUTE · {}",
                    agent_title.to_uppercase()
                )))
                .child(header_actions),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        theme::INK,
                        route.display_full.clone(),
                    )
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!("pin gen {}", route.pin_generation),
                )),
        )
        .child(components::hairline_h())
        .child(route_kv_row(
            "Harness",
            if route.harness_key.is_empty() {
                "Default"
            } else {
                &route.harness_key
            },
            bump,
        ))
        .child(route_kv_row(
            "Model",
            if route.model_key.is_empty() {
                "Default"
            } else {
                &route.model_key
            },
            bump,
        ))
        .child(route_kv_row(
            "Account",
            if route.account_key.is_empty() {
                "Unpinned"
            } else {
                &route.account_key
            },
            bump,
        ));

    if let Some(pct) = route.quota_remaining_pct {
        let quota_value = match &route.quota_reset_hint {
            Some(hint) => format!("{pct}% remaining · {hint}"),
            None => format!("{pct}% remaining"),
        };
        active_route_card = active_route_card
            .child(components::hairline_h())
            .child(route_kv_row("Quota", &quota_value, bump));
    }

    let handoff_card = match &route.latest_handoff {
        Some(ev) => {
            let from = ev
                .from_route
                .as_ref()
                .map(|r| r.model_key.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("previous route");
            let to = ev
                .to_route
                .as_ref()
                .map(|r| r.model_key.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("current route");
            card()
                .child(components::section_label("LATEST CONTEXT HANDOFF"))
                .child(components::mono(
                    theme::size::CHROME + bump,
                    theme::INK,
                    format!("{from} → {to}"),
                ))
        }
        None => card()
            .child(components::section_label("CONTEXT HANDOFF"))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No context handoffs recorded for this agent in the current thread.",
            )),
    };

    div()
        .id("details-route-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .overflow_y_scroll()
        .child(active_route_card)
        .child(handoff_card)
        .into_any_element()
}

fn route_kv_row(label: &str, value: &str, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            label.to_owned(),
        ))
        .child(components::mono(
            theme::size::CHROME_SMALL + bump,
            theme::BODY,
            value.to_owned(),
        ))
}

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
}

fn badge(
    label: impl Into<SharedString>,
    fill: theme::Token,
    text: theme::Token,
    bump: f32,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .bg(fill)
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
        .text_color(text)
        .child(label.into())
}

fn render_resources(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let (gpu_acquired, compile_released) = cx
        .try_global::<DetailsUiState>()
        .map(|s| (s.gpu_acquired, s.compile_released))
        .unwrap_or_default();

    let metrics = [
        ("CPU", "41%", 0.41_f32, AgentState::Running.color()),
        ("Memory", "68%", 0.68_f32, AgentState::Waiting.color()),
        ("Swap", "2%", 0.02_f32, theme::MUTED),
        ("North left", "62%", 0.62_f32, AgentState::Running.color()),
    ];

    let telemetry = div()
        .flex()
        .flex_row()
        .gap(px(10.0))
        .children(metrics.into_iter().map(|(label, value, frac, fill)| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            label,
                        ))
                        .child(
                            components::mono(theme::size::CHROME + bump, theme::INK, value)
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(components::progress_bar(frac, fill))
        }));

    let owned_resources = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("OWNED RESOURCES"))
                .child(badge(
                    "Wedged",
                    theme::STATUS_RED,
                    AgentState::Failed.color(),
                    bump,
                )),
        )
        .child(owned_row(
            "cargo test -p delivery",
            "Map view · pid 4411 · This Mac",
            "Running · 06:43",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
            bump,
        ))
        .child(components::hairline_h())
        .child(owned_row(
            "cargo build -p events",
            "Events · pid 4420 · This Mac",
            "Wedged · 12:08",
            theme::STATUS_RED,
            AgentState::Failed.color(),
            bump,
        ));

    let compile_status = if compile_released {
        ("compile · 0/2", "Released", "Available", false)
    } else {
        (
            "compile · 2/2",
            "held 06:12",
            "Map view, Events · 2 waiting",
            true,
        )
    };
    let gpu_status = if gpu_acquired {
        ("gpu · 1/1", "held 00:01", "Replay tests · Studio", true)
    } else {
        ("gpu · 0/1", "Available", "Studio GPU slot", false)
    };

    let leases = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("ACTIVE RUNTIME LEASES"))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            components::danger_button(
                                "details-force-release",
                                if compile_released {
                                    "Restore lease"
                                } else {
                                    "Force release"
                                },
                            )
                            .h(px(26.0))
                            .on_click(cx.listener(
                                |_, _: &ClickEvent, _, cx| {
                                    let ui = cx.default_global::<DetailsUiState>();
                                    ui.compile_released = !ui.compile_released;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            components::primary_button(
                                "details-acquire-lease",
                                if gpu_acquired {
                                    "Release gpu"
                                } else {
                                    "Acquire lease"
                                },
                            )
                            .h(px(26.0))
                            .on_click(cx.listener(
                                |_, _: &ClickEvent, _, cx| {
                                    let ui = cx.default_global::<DetailsUiState>();
                                    ui.gpu_acquired = !ui.gpu_acquired;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        )
        .child(lease_row(
            compile_status.0,
            compile_status.1,
            compile_status.2,
            compile_status.3,
            bump,
        ))
        .child(components::hairline_h())
        .child(lease_row(
            "cargo-build · 1/1",
            "held 12:08",
            "Map view · This Mac",
            true,
            bump,
        ))
        .child(components::hairline_h())
        .child(lease_row(
            gpu_status.0,
            gpu_status.1,
            gpu_status.2,
            gpu_status.3,
            bump,
        ));

    div()
        .id("details-resources-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .overflow_y_scroll()
        .child(telemetry)
        .child(owned_resources)
        .child(leases)
        .into_any_element()
}

fn owned_row(
    cmd: &str,
    meta: &str,
    state_label: &str,
    fill: theme::Token,
    text: theme::Token,
    bump: f32,
) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(components::mono(
                    theme::size::CHROME + bump,
                    theme::INK,
                    cmd.to_owned(),
                ))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::MUTED,
                    meta.to_owned(),
                )),
        )
        .child(badge(state_label.to_owned(), fill, text, bump))
}

fn lease_row(name: &str, held: &str, holders: &str, busy: bool, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            components::mono(
                                theme::size::CHROME + bump,
                                theme::INK,
                                name.to_owned(),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            held.to_owned(),
                        )),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    holders.to_owned(),
                )),
        )
        .child(if busy {
            badge(
                "In use",
                theme::STATUS_WARN,
                AgentState::NeedsYou.color(),
                bump,
            )
        } else {
            badge(
                "Available",
                theme::STATUS_POSITIVE,
                AgentState::Running.color(),
                bump,
            )
        })
}

fn render_ownership(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let granted = cx
        .try_global::<DetailsUiState>()
        .is_some_and(|s| s.files_granted);

    let rows = [
        (
            "src/location/stream.rs",
            "Location stream",
            "atlas-api",
            !granted,
        ),
        ("src/map/courier_layer.tsx", "Map view", "atlas-app", false),
        ("src/events/position.rs", "Events", "atlas-api", false),
        (
            "tests/replay/offline.rs",
            "Replay tests",
            "atlas-app",
            false,
        ),
    ];

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .pb(px(4.0))
        .border_b_1()
        .border_color(theme::LINE)
        .child(div().flex_1().child(components::section_label("FILE")))
        .child(div().w(px(130.0)).child(components::section_label("OWNER")))
        .child(
            div()
                .w(px(100.0))
                .child(components::section_label("REPOSITORY")),
        )
        .child(div().w(px(96.0)).child(components::section_label("LOCK")));

    let mut table = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("FILE OWNERSHIP"))
                .child(
                    components::primary_button(
                        "details-grant-files",
                        if granted { "Granted" } else { "Grant files" },
                    )
                    .h(px(26.0))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        let ui = cx.default_global::<DetailsUiState>();
                        ui.files_granted = !ui.files_granted;
                        cx.notify();
                    })),
                ),
        )
        .child(header);

    for (path, owner, repo, contested) in rows {
        table = table.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .py(px(6.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .bg(if contested {
                    theme::STATUS_WARN
                } else {
                    theme::PANEL
                })
                .child(
                    div().flex_1().min_w(px(0.0)).child(
                        components::mono(
                            theme::size::CHROME_SMALL + bump,
                            theme::INK,
                            path.to_owned(),
                        )
                        .truncate(),
                    ),
                )
                .child(div().w(px(130.0)).child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    owner,
                )))
                .child(div().w(px(100.0)).child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    repo,
                )))
                .child(div().w(px(96.0)).child(if contested {
                    badge(
                        "Contested",
                        theme::STATUS_RED,
                        AgentState::Failed.color(),
                        bump,
                    )
                } else {
                    badge(
                        "Exclusive",
                        theme::STATUS_BLUE,
                        AgentState::Waiting.color(),
                        bump,
                    )
                })),
        );
    }

    let worktrees = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("UMBRELLA WORKTREES"))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    "Auto-clean on merge",
                )),
        )
        .child(worktree_row(
            "atlas-app",
            "main → feat/live-map #248",
            "Auto-clean on merge",
            bump,
        ))
        .child(components::hairline_h())
        .child(worktree_row(
            "atlas-api",
            "main → feat/stream #193",
            "Auto-clean on merge",
            bump,
        ));

    div()
        .id("details-ownership-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .overflow_y_scroll()
        .child(table)
        .child(worktrees)
        .into_any_element()
}

fn worktree_row(repo: &str, branch: &str, policy: &str, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    components::mono(theme::size::CHROME + bump, theme::INK, repo.to_owned())
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(components::mono(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    branch.to_owned(),
                )),
        )
        .child(badge(policy.to_owned(), theme::RAISED, theme::MUTED, bump))
}

fn render_contracts(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let contracts = [
        (
            "C1 Position",
            "PositionEvent { courier_id, lat, lng, ts }",
            "Verified",
            true,
        ),
        (
            "C2 StreamFrame",
            "Monotonic sequence & heartbeat envelope",
            "Verified",
            true,
        ),
        (
            "C3 FallbackMarker",
            "Offline last-known pin contract",
            "In review",
            false,
        ),
        (
            "C4 ReplayCase",
            "Deterministic 8-case route fixture",
            "Verified",
            true,
        ),
        (
            "C5 ExportDay",
            "Local-day boundary invariant",
            "Pending",
            false,
        ),
        (
            "C6 bind_feed",
            "Client map subscription hook",
            "Verified",
            true,
        ),
    ];

    let artifacts = [
        ("replay.json · 8 cases", "48 KB · head b21a4dc"),
        ("offline-route.mp4 · 00:42", "3.4 MB · Map view"),
        ("ios-replay.log · 148 lines", "14 KB · iOS tests"),
    ];

    let mut scroll = div()
        .id("details-contracts-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .overflow_y_scroll();

    if session.is_paused() {
        scroll = scroll.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::STATUS_WARN)
                .border_1()
                .border_color(AgentState::NeedsYou.color())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(badge(
                            "Paused",
                            theme::PANEL,
                            AgentState::NeedsYou.color(),
                            bump,
                        ))
                        .child(
                            components::text(
                                theme::size::CHROME + bump,
                                theme::INK,
                                "Paused · 6 checkpoints saved",
                            )
                            .font_weight(FontWeight::MEDIUM),
                        ),
                )
                .child(
                    components::primary_button("details-resume-tree", "Resume Thread")
                        .h(px(28.0))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.pause_or_resume_tree(cx);
                        })),
                ),
        );
    }

    let mut contracts_card = card().child(components::section_label("CONTRACTS · C1–C6"));
    for (index, (name, summary, status, verified)) in contracts.into_iter().enumerate() {
        if index > 0 {
            contracts_card = contracts_card.child(components::hairline_h());
        }
        contracts_card = contracts_card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            components::mono(
                                theme::size::CHROME + bump,
                                theme::INK,
                                name.to_owned(),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            summary,
                        )),
                )
                .child(if verified {
                    badge(
                        status,
                        theme::STATUS_POSITIVE,
                        AgentState::Running.color(),
                        bump,
                    )
                } else {
                    badge(
                        status,
                        theme::STATUS_WARN,
                        AgentState::NeedsYou.color(),
                        bump,
                    )
                }),
        );
    }

    let mut artifacts_card = card().child(components::section_label("ARTIFACTS"));
    for (index, (name, meta)) in artifacts.into_iter().enumerate() {
        if index > 0 {
            artifacts_card = artifacts_card.child(components::hairline_h());
        }
        artifacts_card = artifacts_card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::mono(
                    theme::size::CHROME + bump,
                    theme::INK,
                    name.to_owned(),
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    meta.to_owned(),
                )),
        );
    }
    artifacts_card = artifacts_card.child(components::hairline_h()).child(
        components::secondary_button("details-open-design-inspector", "Open Design Inspector")
            .h(px(26.0))
            .gap(px(5.0))
            .child(components::icon("drafting-compass", 12.0, theme::MUTED))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                open_design_inspector(s, None, cx);
            })),
    );

    let verification_note = card()
        .child(components::section_label("VERIFICATION NOTE"))
        .child(components::text(
            theme::size::CHROME + bump,
            theme::BODY,
            "All verified contracts match exact head b21a4dc. C3 FallbackMarker and C5 ExportDay remain gated until review and replay checks complete.",
        ));

    scroll
        .child(contracts_card)
        .child(artifacts_card)
        .child(verification_note)
        .into_any_element()
}

fn render_stages(
    session: &DesktopSession,
    selected_agent_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let acked = cx
        .try_global::<DetailsUiState>()
        .is_some_and(|s| s.escalation_acknowledged);

    let agent = selected_agent_id.and_then(|id| session.agent(id));
    let agent_title = agent
        .map(|a| a.title.clone())
        .or_else(|| selected_agent_id.map(str::to_owned))
        .unwrap_or_else(|| "Agent".to_owned());
    let thread_id = selected_agent_id
        .and_then(|id| session.resolve_agent_target(id))
        .map(|t| t.thread_id)
        .or_else(|| agent.map(|a| a.thread_id.clone()));

    let stages = [
        ("Research", true, false),
        ("Spec", true, false),
        ("Build", false, true),
        ("Review", false, false),
        ("Verify", false, false),
        ("Ship", false, false),
    ];

    let track = card()
        .child(components::section_label("FEATURE STAGES"))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(6.0))
                .children(
                    stages
                        .into_iter()
                        .enumerate()
                        .map(|(i, (name, done, current))| {
                            let chip = div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .h(px(26.0))
                                .px(px(10.0))
                                .rounded_full()
                                .bg(if current {
                                    theme::TINT
                                } else if done {
                                    theme::STATUS_POSITIVE
                                } else {
                                    theme::TILE
                                })
                                .border_1()
                                .border_color(if current {
                                    theme::PRIMARY
                                } else {
                                    theme::CARD_EDGE
                                })
                                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                                .text_color(if current {
                                    theme::INK
                                } else if done {
                                    AgentState::Running.color()
                                } else {
                                    theme::MUTED
                                })
                                .child(if done {
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(components::icon(
                                            "check",
                                            12.0,
                                            AgentState::Running.color(),
                                        ))
                                        .child(name)
                                } else {
                                    div().child(name)
                                });
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(chip)
                                .when(i < 5, |el| {
                                    el.child(components::icon("arrow-right", 12.0, theme::TERTIARY))
                                })
                        }),
                ),
        );

    let checks = [
        ("PositionEvent schema frozen", true),
        ("Map view courier interpolation", true),
        ("Replay fixtures seeded (8 cases)", true),
        ("Stream reconnect backoff verified", true),
        ("Refresh cadence confirmed by owner", false),
        ("Offline fallback marker gate", false),
    ];

    let mut checklist = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::section_label("BUILD CHECKLIST"))
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                "4 / 6 satisfied",
            )),
    );
    for (title, ok) in checks {
        checklist = checklist.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    if ok { "circle-check" } else { "circle" },
                    13.0,
                    if ok {
                        AgentState::Running.color()
                    } else {
                        theme::TERTIARY
                    },
                ))
                .child(components::text(
                    theme::size::CHROME + bump,
                    if ok { theme::BODY } else { theme::MUTED },
                    title,
                )),
        );
    }

    let queued_todos: Vec<(String, String, theme::Token)> = thread_id
        .as_deref()
        .map(|tid| {
            session
                .snapshot
                .queue_view(tid)
                .into_iter()
                .map(|item| {
                    let label = item
                        .text
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| format!("Queued item {}", item.item_id));
                    let (state, color) = if item.held {
                        ("Held".to_owned(), AgentState::NeedsYou.color())
                    } else {
                        ("Queued".to_owned(), AgentState::Waiting.color())
                    };
                    (label, state, color)
                })
                .collect()
        })
        .unwrap_or_default();

    let mut agent_todos = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::section_label(format!(
                "{} TODOS",
                agent_title.to_uppercase()
            )))
            .child(
                components::primary_button(
                    "details-ack-escalation",
                    if acked {
                        "Escalation acknowledged"
                    } else {
                        "Acknowledge escalation"
                    },
                )
                .h(px(26.0))
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DetailsUiState>();
                    ui.escalation_acknowledged = !ui.escalation_acknowledged;
                    cx.notify();
                })),
            ),
    );
    if queued_todos.is_empty() {
        agent_todos = agent_todos.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!("No queued follow-up todos for {agent_title}."),
        ));
    } else {
        for (index, (title, state, color)) in queued_todos.into_iter().enumerate() {
            if index > 0 {
                agent_todos = agent_todos.child(components::hairline_h());
            }
            agent_todos = agent_todos.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(components::text(
                        theme::size::CHROME + bump,
                        theme::INK,
                        title,
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        color,
                        state,
                    )),
            );
        }
    }

    div()
        .id("details-stages-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .overflow_y_scroll()
        .child(track)
        .child(checklist)
        .child(agent_todos)
        .into_any_element()
}

fn set_error(session: &mut DesktopSession, message: &str, cx: &mut Context<DesktopSession>) {
    session.status_notice = None;
    session.last_error = Some(message.to_owned());
    cx.notify();
}

fn resolve_watcher_target(session: &DesktopSession) -> Option<AgentTarget> {
    if let Some(selected_id) = session.selected_agent_id.as_deref()
        && session
            .snapshot
            .agents
            .get(selected_id)
            .is_some_and(|a| a.role_key == "watcher")
        && let Some(target) = session.resolve_agent_target(selected_id)
    {
        return Some(target);
    }
    if let Some(id) = session
        .snapshot
        .agents
        .iter()
        .find(|(id, a)| {
            a.role_key == "watcher" && session.mission_id_for_agent(id) == session.active_mission_id
        })
        .map(|(id, _)| id.clone())
        && let Some(target) = session.resolve_agent_target(&id)
    {
        return Some(target);
    }
    if let Some(id) = session
        .snapshot
        .agents
        .iter()
        .find(|(_, a)| a.role_key == "watcher")
        .map(|(id, _)| id.clone())
        && let Some(target) = session.resolve_agent_target(&id)
    {
        return Some(target);
    }
    session
        .composer_target_agent_id()
        .and_then(|id| session.resolve_agent_target(&id))
}

fn render_watcher(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let watcher_target = resolve_watcher_target(session);
    let watcher_agent = watcher_target
        .as_ref()
        .and_then(|target| session.snapshot.agents.get(&target.agent_id));
    let watcher_paused = watcher_target
        .as_ref()
        .is_some_and(|target| session.is_watcher_agent_paused(&target.agent_id))
        || watcher_agent.is_some_and(is_watcher_paused);
    let watcher_state = if watcher_paused {
        watcher_agent
            .and_then(|agent| AgentState::from_wire(agent.state))
            .filter(|state| matches!(state, AgentState::Queued | AgentState::Stopped))
            .unwrap_or(AgentState::Stopped)
    } else {
        watcher_agent
            .and_then(|agent| AgentState::from_wire(agent.state))
            .unwrap_or(AgentState::Waiting)
    };
    let toggle_target = watcher_target.clone();
    let toggle_icon = if watcher_paused { "play" } else { "pause" };
    let toggle_label = if watcher_paused {
        "Resume watcher"
    } else {
        "Pause watcher"
    };
    let next_enabled = watcher_paused;

    let cadence = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::icon("radar", 14.0, theme::BODY))
                        .child(components::section_label("PR WATCH · EVERY 30M"))
                        .child(components::status_badge(watcher_state)),
                )
                .child(
                    div().flex().flex_row().items_center().gap(px(6.0)).child(
                        div()
                            .id("watcher-toggle-pause")
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(6.0))
                            .h(px(26.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .bg(theme::PANEL)
                            .border_1()
                            .border_color(theme::CARD_EDGE)
                            .hover(|s| s.border_color(theme::HOVER_EDGE))
                            .text_size(theme::type_px(theme::size::CHROME, bump))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if watcher_paused {
                                theme::ACCENT
                            } else {
                                theme::BODY
                            })
                            .cursor_pointer()
                            .child(components::icon(
                                toggle_icon,
                                12.0,
                                if watcher_paused {
                                    theme::ACCENT
                                } else {
                                    theme::MUTED
                                },
                            ))
                            .child(toggle_label)
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                if let Some(target) = toggle_target.clone() {
                                    s.set_watcher_enabled(&target, next_enabled, cx);
                                } else {
                                    set_error(s, "No watcher target available", cx);
                                }
                            })),
                    ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(cadence_step("Observe", "Poll PRs #248, #193, #251", bump))
                .child(components::icon("arrow-right", 12.0, theme::TERTIARY))
                .child(cadence_step(
                    "Compare",
                    "Diff check status & head SHA",
                    bump,
                ))
                .child(components::icon("arrow-right", 12.0, theme::TERTIARY))
                .child(cadence_step("Notify", "Wake Root on failure only", bump)),
        );

    let trigger_items = [
        "Failing CI check on tracked PRs (#248, #193, #251)",
        "Review verdict change or head SHA drift",
        "Merge conflict introduced on main",
    ];
    let triggers = card()
        .child(components::section_label("TRIGGERS"))
        .children(trigger_items.into_iter().map(|line| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("circle-dot", 10.0, theme::TERTIARY))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    line,
                ))
        }));

    let runs = [
        ("10:30", "Quiet", "2s", true),
        ("10:00", "Quiet", "2s", true),
        ("09:30", "Notified", "3s", false),
        ("09:00", "Quiet", "2s", true),
    ];

    let mut last_runs = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::section_label("LAST RUNS"))
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                "4 of 26",
            )),
    );
    for (index, (time, outcome, dur, quiet)) in runs.into_iter().enumerate() {
        if index > 0 {
            last_runs = last_runs.child(components::hairline_h());
        }
        last_runs = last_runs.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::mono(
                    theme::size::CHROME_SMALL + bump,
                    theme::INK,
                    time,
                ))
                .child(badge(
                    outcome,
                    if quiet {
                        theme::RAISED
                    } else {
                        theme::STATUS_WARN
                    },
                    if quiet {
                        theme::MUTED
                    } else {
                        AgentState::NeedsYou.color()
                    },
                    bump,
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    dur,
                )),
        );
    }

    div()
        .id("details-watcher-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .overflow_y_scroll()
        .child(cadence)
        .child(triggers)
        .child(last_runs)
        .into_any_element()
}

fn cadence_step(title: &str, subtitle: &str, bump: f32) -> gpui::Div {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .p(px(10.0))
        .rounded(px(6.0))
        .bg(theme::TILE)
        .border_1()
        .border_color(theme::LINE)
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, title.to_owned())
                .font_weight(FontWeight::MEDIUM),
        )
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::MUTED,
            subtitle.to_owned(),
        ))
}

#[derive(Clone)]
struct LogEntry {
    prefix: String,
    text: String,
    color: theme::Token,
}

fn format_log_timestamp(item: &v1::TranscriptItem) -> String {
    if let Some(ts) = item.occurred_at.as_ref()
        && ts.seconds >= 0
    {
        let secs = ts.seconds % 86_400;
        let hours = secs / 3_600;
        let minutes = (secs % 3_600) / 60;
        let seconds = secs % 60;
        return format!("{hours:02}:{minutes:02}:{seconds:02}");
    }
    format!("#{:03}", item.ordinal)
}

fn format_transcript_log_entry(item: &v1::TranscriptItem) -> Option<LogEntry> {
    let prefix = format_log_timestamp(item);
    match item.body.as_ref()? {
        v1::transcript_item::Body::Tool(tool) => {
            let outcome = tool
                .outcome
                .and_then(|code| v1::ToolOutcome::try_from(code).ok());
            let (tag, color) = match outcome {
                Some(v1::ToolOutcome::Succeeded) => ("ok", AgentState::Running.color()),
                Some(v1::ToolOutcome::Failed) => ("err", AgentState::Failed.color()),
                Some(v1::ToolOutcome::Ambiguous) => ("warn", AgentState::NeedsYou.color()),
                Some(v1::ToolOutcome::Pending) | None => ("run", theme::INK),
            };
            let detail = if tool.summary.is_empty() {
                tool.tool_key.clone()
            } else {
                format!("{}: {}", tool.tool_key, tool.summary)
            };
            Some(LogEntry {
                prefix,
                text: format!("[tool/{tag}] {detail}"),
                color,
            })
        }
        v1::transcript_item::Body::Text(seg) => {
            let trimmed = seg.text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let text = if seg.author_id.is_empty() {
                trimmed.to_owned()
            } else {
                format!("[{}] {trimmed}", seg.author_id)
            };
            Some(LogEntry {
                prefix,
                text,
                color: theme::BODY,
            })
        }
        v1::transcript_item::Body::Spawn(spawn) => Some(LogEntry {
            prefix,
            text: format!(
                "[spawn] {} ({}) · {}",
                spawn.title, spawn.role_key, spawn.child_agent_id
            ),
            color: theme::ACCENT,
        }),
        v1::transcript_item::Body::Approval(approval) => Some(LogEntry {
            prefix,
            text: format!("[approval] {}", approval.summary),
            color: AgentState::NeedsYou.color(),
        }),
        v1::transcript_item::Body::Marker(marker) => Some(LogEntry {
            prefix,
            text: format!("[marker] {}", marker.label),
            color: theme::MUTED,
        }),
        v1::transcript_item::Body::Evidence(ev) => Some(LogEntry {
            prefix,
            text: format!("[evidence] {}", ev.id),
            color: theme::MUTED,
        }),
        v1::transcript_item::Body::Handoff(notice) => Some(LogEntry {
            prefix,
            text: format!(
                "[context handoff] {} -> {}",
                notice
                    .from_route
                    .as_ref()
                    .map(|r| r.model_key.as_str())
                    .unwrap_or("unknown"),
                notice
                    .to_route
                    .as_ref()
                    .map(|r| r.model_key.as_str())
                    .unwrap_or("unknown"),
            ),
            color: theme::MUTED,
        }),
    }
}

fn filter_log_entries(entries: Vec<LogEntry>, query: &str) -> Vec<LogEntry> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return entries;
    }
    entries
        .into_iter()
        .filter(|e| {
            e.text.to_ascii_lowercase().contains(&needle)
                || e.prefix.to_ascii_lowercase().contains(&needle)
        })
        .collect()
}

fn sync_log_list_state(
    ui: &mut DetailsUiState,
    stream_key: String,
    count: usize,
    follow: bool,
) -> ListState {
    let mode = if follow {
        FollowMode::Tail
    } else {
        FollowMode::Normal
    };
    let state = ui.log_list_state.get_or_insert_with(|| {
        let s = ListState::new(count, ListAlignment::Top, px(240.0));
        s.set_follow_mode(mode);
        s
    });
    state.set_follow_mode(mode);

    if ui.log_list_stream_key != stream_key {
        state.reset(count);
        if follow && count > 0 {
            state.scroll_to_end();
        }
        ui.log_list_stream_key = stream_key;
        ui.log_list_count = count;
    } else if ui.log_list_count != count {
        if count > ui.log_list_count {
            state.splice(
                ui.log_list_count..ui.log_list_count,
                count - ui.log_list_count,
            );
        } else {
            state.reset(count);
        }
        ui.log_list_count = count;
    }
    state.clone()
}

fn render_log(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let (find_open, follow) = cx
        .try_global::<DetailsUiState>()
        .map(|s| (s.log_find_open, s.log_follow))
        .unwrap_or((false, true));
    let find_input = ensure_log_find_input(cx);
    let find_query = if find_open {
        find_input.read(cx).text().to_owned()
    } else {
        String::new()
    };

    let store_snap = session.store.snapshot();
    let target_id = session.composer_target_agent_id();
    let target = target_id
        .as_deref()
        .and_then(|id| session.resolve_agent_target(id));
    let agent = target_id.as_deref().and_then(|id| {
        session
            .snapshot
            .agents
            .get(id)
            .or_else(|| store_snap.agents.get(id))
    });

    let agent_title = agent
        .map(|a| a.title.clone())
        .or_else(|| target_id.clone())
        .unwrap_or_else(|| "No agent selected".to_owned());
    let agent_role = agent.map_or("coordinator", |a| a.role_key.as_str());
    let agent_state = agent.and_then(|a| AgentState::from_wire(a.state));
    let thread_id = target
        .as_ref()
        .map(|t| t.thread_id.clone())
        .or_else(|| agent.map(|a| a.thread_id.clone()));

    let mut raw_items: Vec<&v1::TranscriptItem> = match thread_id.as_deref() {
        Some(tid) => {
            let from_session: Vec<&v1::TranscriptItem> = session
                .snapshot
                .transcript
                .values()
                .filter(|item| item.thread_id == tid)
                .collect();
            if from_session.is_empty() {
                store_snap
                    .transcript
                    .values()
                    .filter(|item| item.thread_id == tid)
                    .collect()
            } else {
                from_session
            }
        }
        None => Vec::new(),
    };
    raw_items.sort_by(|a, b| {
        a.ordinal
            .cmp(&b.ordinal)
            .then_with(|| a.turn_id.cmp(&b.turn_id))
    });

    let all_entries: Vec<LogEntry> = raw_items
        .into_iter()
        .filter_map(format_transcript_log_entry)
        .collect();
    let total_count = all_entries.len();
    let entries = Arc::new(filter_log_entries(all_entries, &find_query));
    let matched_count = entries.len();

    let subtitle = match thread_id.as_deref() {
        Some(tid) if !find_query.trim().is_empty() => {
            format!("{tid} · {matched_count}/{total_count} entries · read-only")
        }
        Some(tid) => format!("{tid} · {total_count} entries · read-only"),
        None => "Select an agent · read-only".to_owned(),
    };
    let stop_target = target.clone();

    let mut title_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(components::icon(
            theme::role_icon_name(agent_role),
            14.0,
            theme::BODY,
        ))
        .child(
            components::mono(theme::size::CHROME + bump, theme::INK, agent_title.clone())
                .font_weight(FontWeight::MEDIUM),
        );
    if let Some(state) = agent_state {
        title_row = title_row.child(components::status_badge(state));
    }
    title_row = title_row.child(components::mono(
        theme::size::MONO_COUNTER + bump,
        theme::TERTIARY,
        subtitle,
    ));

    let find_input_for_toggle = find_input.clone();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(title_row)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    components::secondary_button("log-find", "Find")
                        .h(px(26.0))
                        .border_color(if find_open {
                            theme::PRIMARY
                        } else {
                            theme::CARD_EDGE
                        })
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            let ui = cx.default_global::<DetailsUiState>();
                            ui.log_find_open = !ui.log_find_open;
                            if ui.log_find_open {
                                find_input_for_toggle.update(cx, |i, cx| i.focus(window, cx));
                            }
                            cx.notify();
                        })),
                )
                .child(
                    components::pill_chip("Follow output", follow)
                        .id("log-follow")
                        .cursor_pointer()
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            let ui = cx.default_global::<DetailsUiState>();
                            ui.log_follow = !ui.log_follow;
                            if let Some(state) = ui.log_list_state.as_ref() {
                                state.set_follow_mode(if ui.log_follow {
                                    FollowMode::Tail
                                } else {
                                    FollowMode::Normal
                                });
                                if ui.log_follow && ui.log_list_count > 0 {
                                    state.scroll_to_end();
                                }
                            }
                            cx.notify();
                        })),
                )
                .child(
                    components::danger_button("log-kill-command", "Stop agent")
                        .h(px(26.0))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            if let Some(target) = stop_target.clone() {
                                s.stop_thread(&target, false, cx);
                            } else {
                                set_error(s, "No agent selected to stop", cx);
                            }
                        })),
                ),
        );

    let mut container = div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(14.0))
        .overflow_hidden()
        .child(header);

    if find_open {
        let count_copy = if find_query.trim().is_empty() {
            format!("{total_count} entries")
        } else {
            format!("{matched_count} / {total_count} matches")
        };
        let mut find_right =
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    count_copy,
                ));
        if !find_query.is_empty() {
            let input_to_clear = find_input.clone();
            find_right = find_right.child(
                div()
                    .id("details-log-find-clear")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(px(4.0))
                    .hover(|s| s.bg(theme::RAISED))
                    .cursor_pointer()
                    .tooltip(components::text_tooltip("Clear filter"))
                    .child(components::icon("x", 12.0, theme::MUTED))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        input_to_clear.update(cx, |i, cx| i.clear(cx));
                        cx.notify();
                    })),
            );
        }
        container = container.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .min_h(px(32.0))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::INPUT_EDGE)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::icon("search", 12.0, theme::MUTED))
                        .child(div().flex_1().min_w_0().child(find_input.clone())),
                )
                .child(find_right),
        );
    }

    let log_surface = if entries.is_empty() {
        let empty_copy = if !find_query.trim().is_empty() {
            format!("No log entries matching \"{}\".", find_query.trim())
        } else if target_id.is_some() {
            format!("No transcript or tool activity recorded yet for {agent_title}.")
        } else {
            "Select an agent to inspect its live activity log.".to_owned()
        };
        div()
            .id("details-log-output")
            .flex_1()
            .flex()
            .flex_col()
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::BG)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .child(components::icon("logs", 15.0, theme::TERTIARY))
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        empty_copy,
                    )),
            )
            .into_any_element()
    } else {
        let stream_key = format!(
            "{}::{}",
            thread_id.as_deref().unwrap_or(""),
            find_query.trim().to_ascii_lowercase()
        );
        let list_state = sync_log_list_state(
            cx.default_global::<DetailsUiState>(),
            stream_key,
            entries.len(),
            follow,
        );
        let entries_for_list = entries.clone();
        div()
            .id("details-log-output")
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::BG)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .overflow_hidden()
            .child(
                list(list_state, move |ix, _window, _cx| {
                    let Some(entry) = entries_for_list.get(ix) else {
                        return div().into_any_element();
                    };
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(10.0))
                        .pb(px(4.0))
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                        .line_height(px(theme::size::MONO_LOG_LINE + bump))
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme::TERTIARY)
                                .child(entry.prefix.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(entry.color)
                                .child(entry.text.clone()),
                        )
                        .into_any_element()
                })
                .size_full(),
            )
            .into_any_element()
    };

    container
        .child(log_surface)
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            "Read-only output log · Closing logs leaves execution intact",
        ))
        .into_any_element()
}

trait FluentWhen: Sized {
    fn when(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if cond { f(self) } else { self }
    }
}

impl<E> FluentWhen for E {}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AssetSource;

    #[test]
    fn details_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
        for name in [
            "cpu",
            "shield-check",
            "file-text",
            "list-checks",
            "radar",
            "logs",
            "arrow-left-right",
            "rotate-ccw",
            "search",
            "x",
            "check",
            "arrow-right",
            "circle-check",
            "circle",
            "circle-dot",
            "play",
            "pause",
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing details icon: {path}"
            );
        }
    }

    #[test]
    fn filter_log_entries_matches_case_insensitively() {
        let entries = vec![
            LogEntry {
                prefix: "10:00:01".to_owned(),
                text: "[tool/ok] cargo test".to_owned(),
                color: theme::BODY,
            },
            LogEntry {
                prefix: "10:00:02".to_owned(),
                text: "[context handoff] gpt-5 -> claude-sonnet".to_owned(),
                color: theme::MUTED,
            },
        ];
        let matched = filter_log_entries(entries.clone(), "HANDOFF");
        assert_eq!(matched.len(), 1);
        assert!(matched[0].text.contains("context handoff"));

        let all = filter_log_entries(entries, "   ");
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn format_transcript_log_entry_uses_context_handoff_label() {
        let item = v1::TranscriptItem {
            ordinal: 7,
            body: Some(v1::transcript_item::Body::Handoff(v1::HandoffNotice {
                from_route: Some(v1::RouteTarget {
                    model_key: "gpt-5".to_owned(),
                    ..Default::default()
                }),
                to_route: Some(v1::RouteTarget {
                    model_key: "claude-sonnet".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        let entry = format_transcript_log_entry(&item).expect("handoff should format");
        assert_eq!(entry.text, "[context handoff] gpt-5 -> claude-sonnet");
    }
}
