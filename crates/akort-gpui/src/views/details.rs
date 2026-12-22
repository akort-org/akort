//! Details: Resources, Ownership, Contracts, Stages, Route, Watcher and virtualized Log, scoped to the selected agent.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, FollowMode, FontWeight, Global, InteractiveElement,
    IntoElement, ListAlignment, ListState, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Subscription, div, list, px,
};

mod chrome;
mod contracts;
mod leases;
pub(in crate::views) mod live;
mod log;
mod ownership;
mod resources;
mod route;
mod stages;
mod watcher;

use chrome::{
    badge, card, page, page_body, render_selected_agent_header, render_tabs, route_kv_row,
    section_header, status_row,
};
use contracts::render_contracts;
use leases::render_leases;
use log::render_log;
#[cfg(test)]
use log::{LogEntry, filter_log_entries, format_transcript_log_entry};
use ownership::render_ownership;
use resources::render_resources;
use route::render_route;
use stages::render_stages;
use watcher::render_watcher;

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

const SUB_VIEWS: [(DetailsSubView, &str); 6] = [
    (DetailsSubView::Resources, "Resources"),
    (DetailsSubView::Ownership, "Ownership"),
    (DetailsSubView::Contracts, "Contracts"),
    (DetailsSubView::Stages, "Stages"),
    (DetailsSubView::Watcher, "Watcher"),
    (DetailsSubView::Log, "Log"),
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
    lease_armed: Option<leases::Armed>,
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
            lease_armed: None,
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

    let toolbar = render_tabs(session, route_tab_active, design_tab_active, cx);
    let scope_header = render_selected_agent_header(session, selected_agent_id.as_deref(), bump);

    let body = if design_tab_active {
        design_inspector::render_design_inspector_body(session, bump, cx)
    } else if route_tab_active {
        render_route(session, selected_agent_id.as_deref(), bump, cx)
    } else {
        match active {
            DetailsSubView::Resources => render_resources(session, bump, cx),
            DetailsSubView::Ownership => render_ownership(session, bump, cx),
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

fn set_error(session: &mut DesktopSession, message: &str, cx: &mut Context<DesktopSession>) {
    session.status_notice = None;
    session.last_error = Some(message.to_owned());
    cx.notify();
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
