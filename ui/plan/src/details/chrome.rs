//! Details tabs, agent header and shared card parts.

use super::*;

pub(super) fn render_selected_agent_header(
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
        .h(px(32.0))
        .px(px(20.0))
        .bg(theme::BG)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left);
    if let Some(pill) = route_pill {
        row = row.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            pill,
        ));
    }
    row
}

pub(super) fn route_kv_row(label: &str, value: &str, bump: f32) -> gpui::Div {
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

/// A padded section card; every Details page stacks these.
pub(super) fn card() -> gpui::Div {
    components::card().flex_none().gap(px(12.0)).p(px(16.0))
}

/// Section title on the left, at most one control on the right.
pub(super) fn section_header(label: impl Into<SharedString>, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .min_h(px(28.0))
        .child(
            components::title(theme::size::NODE_TITLE + bump, label)
                .min_w_0()
                .truncate(),
        )
}

pub(super) fn page(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(20.0))
}

pub(super) fn page_body() -> gpui::Div {
    components::page_column(960.0).gap(px(16.0))
}

pub(super) fn badge(
    label: impl Into<SharedString>,
    tone: components::Tone,
    bump: f32,
) -> gpui::Div {
    components::state_pill(label, tone.fg(), tone.fill())
        .whitespace_nowrap()
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
}

/// Primary line, muted line and an optional tertiary technical line, with a status on the right.
pub(super) fn status_row(
    primary: gpui::Div,
    secondary: &str,
    technical: &str,
    status: gpui::Div,
    bump: f32,
) -> gpui::Div {
    let small = theme::size::CHROME_SMALL + bump;
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(primary.truncate())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(
                            components::text(small, theme::MUTED, secondary.to_owned())
                                .min_w_0()
                                .truncate(),
                        )
                        .child(
                            components::text(small, theme::TERTIARY, technical.to_owned())
                                .flex_none(),
                        ),
                ),
        )
        .child(status.flex_none())
}

fn tab(
    id: SharedString,
    label: impl Into<SharedString>,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    let selector = id.clone();
    components::pill_chip(label, active)
        .id(id)
        .debug_selector(move || selector.to_string())
        .px(px(6.0))
        .cursor_pointer()
}

pub(super) fn render_tabs(
    session: &DesktopSession,
    route_active: bool,
    design_active: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let active = session.active_details;
    let _ = akort_ui_session::design_gates::watch(session, &session.active_mission_id, cx);
    let design_waiting = akort_ui_session::design_gates::waiting_count(
        &session.snapshot,
        &session.active_mission_id,
    );
    let design_label = if design_waiting > 0 {
        format!("Design ({design_waiting})")
    } else {
        "Design".to_owned()
    };
    let tabs = div()
        .id("details-tabs")
        .flex()
        .flex_1()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(2.0))
        .min_w_0()
        .children(SUB_VIEWS.into_iter().map(|(sub, label)| {
            let is_active = !route_active && !design_active && active == sub;
            tab(format!("details-tab-{label}").into(), label, is_active).on_click(cx.listener(
                move |s, _: &ClickEvent, _, cx| {
                    let tabs = cx.default_global::<DetailsTabs>();
                    tabs.route_active = false;
                    tabs.design_active = false;
                    tabs.last_sub_view = sub;
                    s.active_details = sub;
                    cx.notify();
                },
            ))
        }))
        .child(
            tab("details-tab-Route".into(), "Route", route_active).on_click(cx.listener(
                |_, _: &ClickEvent, _, cx| {
                    let tabs = cx.default_global::<DetailsTabs>();
                    tabs.route_active = true;
                    tabs.design_active = false;
                    cx.notify();
                },
            )),
        )
        .child(
            tab("details-tab-Design".into(), design_label, design_active)
                .debug_selector(|| "design-tab-Design".to_owned())
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    let tabs = cx.default_global::<DetailsTabs>();
                    tabs.design_active = true;
                    tabs.route_active = false;
                    cx.notify();
                })),
        );

    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .gap(px(8.0))
        .min_h(px(PANEL_TOOLBAR_H))
        .px(px(12.0))
        .py(px(4.0))
        .bg(theme::BG)
        .child(tabs)
        .child(
            components::icon_button("details-close", "x", false)
                .tooltip(components::text_tooltip("Close details"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.set_tab(PanelTab::Tree, cx);
                })),
        )
}
