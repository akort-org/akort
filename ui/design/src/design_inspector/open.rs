//! Opens the inspector inside Details, and which of the tabs outside `DetailsSubView` Details shows.

use gpui::{Context, Global};

use crate::v1;
use akort_ui_session::session::{DesktopSession, DetailsSubView, PanelTab};

use super::{akdesign, state};

/// The Route and Design tabs of Details; they close when the session moves to another sub-view.
#[derive(Default)]
pub struct DetailsTabs {
    pub route_active: bool,
    pub design_active: bool,
    pub last_sub_view: DetailsSubView,
}

impl Global for DetailsTabs {}

/// Opens Design Inspector inside Details, optionally targeting a specific plan node.
pub fn open_design_inspector(
    session: &mut DesktopSession,
    node_id: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    state::sync_mission(session, cx);
    if node_id.is_some() {
        state::select_node(node_id, cx);
    }
    {
        let tabs = cx.default_global::<DetailsTabs>();
        tabs.last_sub_view = session.active_details;
        tabs.design_active = true;
        tabs.route_active = false;
    }
    session.set_tab(PanelTab::Details, cx);
    cx.notify();
}

/// Opens Design Inspector inside Details for a standalone `.akdesign` or `.fig` source with an optional target scope.
pub fn open_design_inspector_akdesign_with_target(
    session: &mut DesktopSession,
    source: akdesign::AkDesignSource,
    target: Option<v1::Target>,
    cx: &mut Context<DesktopSession>,
) {
    akdesign::open_akdesign_source_with_target(session, source, target, cx);
    {
        let tabs = cx.default_global::<DetailsTabs>();
        tabs.last_sub_view = session.active_details;
        tabs.design_active = true;
        tabs.route_active = false;
    }
    session.set_tab(PanelTab::Details, cx);
    cx.notify();
}

/// Opens Design Inspector inside Details for a standalone `.akdesign` or `.fig` source.
pub fn open_design_inspector_akdesign(
    session: &mut DesktopSession,
    source: akdesign::AkDesignSource,
    cx: &mut Context<DesktopSession>,
) {
    open_design_inspector_akdesign_with_target(session, source, None, cx);
}
