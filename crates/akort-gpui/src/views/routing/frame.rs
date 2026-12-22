//! Routing & accounts page: settings frame, sub-tabs and the provider list.

use super::*;
use crate::views::settings::nav::{SettingsSection, open_settings_tab, settings_frame};

pub(super) const PAGE_W: f32 = 1080.0;

/// Fills the management area with the Settings nav and the active routing sub-tab.
pub fn render_routing(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let tab = match session.active_management {
        Some(ManagementView::Routing(t)) => t,
        _ => RoutingTab::Pools,
    };
    let bump = layout.type_bump;
    let usage_by_provider = matches!(
        ui_state().lock().usage_scope,
        UsageScope::Account | UsageScope::Provider
    );
    let shows_providers = match tab {
        RoutingTab::Pools => true,
        RoutingTab::Usage => usage_by_provider,
        _ => false,
    };

    let detail = match tab {
        RoutingTab::Pools => pools::render_pools(session, bump, cx),
        RoutingTab::Matrix => matrix::render_matrix(session, bump, cx),
        RoutingTab::Registry => registry::render_registry(session, bump, cx),
        RoutingTab::Roles => roles::render_roles(session, bump, cx),
        RoutingTab::Usage => usage::render_usage(session, layout, cx),
        RoutingTab::Mcp => mcp::render_mcp(session, bump, cx),
    };
    let mut body = div().flex().flex_row().flex_1().min_h_0().w_full();
    if shows_providers {
        let snapshot = &session.snapshot;
        let shown = if tab == RoutingTab::Pools {
            account_setup::page_target(snapshot, cx.entity_id()).map(|target| target.harness)
        } else {
            let selected = ui_state().lock().selected_harness.clone();
            providers::resolve_provider(snapshot, &selected)
        };
        body = body.child(providers::render_provider_list(
            session,
            shown.as_deref(),
            bump,
            cx,
        ));
    }
    let page = col()
        .size_full()
        .child(render_sub_tabs(Some(tab), cx))
        .child(body.child(col().flex_1().h_full().child(detail)));
    settings_frame(SettingsSection::Routing, layout, page, cx)
}

/// Routing sub-tabs; `None` marks the approvals page, which lives in Settings state.
pub(in crate::views) fn render_sub_tabs(
    active: Option<RoutingTab>,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let tabs: [(Option<RoutingTab>, &'static str); 7] = [
        (Some(RoutingTab::Pools), "Accounts"),
        (Some(RoutingTab::Matrix), "Capabilities"),
        (Some(RoutingTab::Roles), "Roles & guidelines"),
        (Some(RoutingTab::Usage), "Usage"),
        (Some(RoutingTab::Mcp), "MCP servers"),
        (Some(RoutingTab::Registry), "Registry"),
        (None, "Approvals"),
    ];
    row()
        .flex_none()
        .h(px(52.0))
        .px(px(20.0))
        .bg(theme::BG)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::segmented(tabs.into_iter().map(
            |(target, label)| {
                components::segment(
                    SharedString::from(format!("routing-tab-{label}")),
                    label,
                    active == target,
                )
                .on_click(cx.listener(
                    move |s, _: &ClickEvent, _, cx| match target {
                        Some(tab) => s.open_management(Some(ManagementView::Routing(tab)), cx),
                        None => open_settings_tab(s, SettingsTab::Routing, cx),
                    },
                ))
            },
        )))
}

pub(super) fn disabled_icon_button(
    id: impl Into<gpui::ElementId>,
    icon_name: &'static str,
    tooltip: &'static str,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.0))
        .cursor_not_allowed()
        .tooltip(components::text_tooltip(tooltip))
        .child(components::icon(icon_name, 14.0, theme::EDGE))
}

pub(super) fn quota_color(used_fraction: f32) -> Token {
    if used_fraction >= 0.95 {
        theme::DANGER
    } else if used_fraction >= 0.6 {
        theme::NEEDS_YOU_DOT
    } else {
        theme::RUNNING_DOT
    }
}
