mod dag;
mod graph;
mod inspector;
mod state;
mod style;
mod tree;

use super::t3_panels::ThreadNavigation;
use crate::layout::LayoutRects;
use crate::local_history::HistoryWorkspace;
use crate::session::DesktopSession;
use gpui::{AnyElement, Context};
pub use state::{clear_selection_for_escape, zoom_in, zoom_out, zoom_reset};

pub fn render_t3_plan(
    workspace: &HistoryWorkspace,
    session: &DesktopSession,
    layout: &LayoutRects,
    bump: f32,
    on_navigate: ThreadNavigation,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if workspace.plans.is_empty() {
        if workspace
            .sections
            .iter()
            .any(|section| section.kind == "plan" && !section.rows.is_empty())
        {
            return super::t3_panels::render_section(workspace, "plan", "plan", bump, on_navigate);
        }
        return crate::views::placeholder("Plan", "No plan recorded for this thread.", bump);
    }
    let win = state::resolve_window_id(session, cx);
    let ui = state::begin_frame(cx, win, &workspace.selected_id, &workspace.plans);
    let Some(plan) = state::resolve_plan(&workspace.plans, ui.selected_plan_id.as_deref()) else {
        return crate::views::placeholder("Plan", "No plan recorded for this thread.", bump);
    };
    let filter = ui.filter();
    let filtered = graph::build_filtered_plan(plan, &filter);
    let highlight = graph::compute_highlight(&filtered, ui.selected_node_id.as_deref());
    let view = state::PlanViewCtx {
        workspace,
        plan,
        filtered: &filtered,
        highlight: &highlight,
        ui: &ui,
        layout,
        bump,
        on_navigate: &on_navigate,
        window_id: win,
    };
    let body = match ui.sub_view {
        state::T3PlanSubView::Dag => {
            let dag = state::update_slot(cx, win, |slot| slot.dag_layout(&filtered));
            dag::render_dag(
                &filtered,
                &dag,
                &highlight,
                win,
                layout.panel_body,
                bump,
                cx,
            )
        }
        state::T3PlanSubView::Tree => tree::render_plan_tree(&view, cx),
        state::T3PlanSubView::Findings => inspector::render_findings_view(&view, cx),
    };
    inspector::compose_plan_panel(&view, cx, body)
}
