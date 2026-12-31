//! Plan: layered DAG canvas with shared perf camera, list, findings, land lane triage gate and file ownership.

mod badges;
mod camera;
mod canvas;
mod card;
mod controls;
mod dag;
mod edge_status;
mod findings;
mod followup;
pub(crate) mod labels;
mod land;
mod list;
pub(crate) mod locks;
mod ownership;
mod page;
mod pipelining;
mod readiness;
mod summary;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
mod toolbar;
mod ui_state;

use gpui::{AnyElement, Context, IntoElement, ParentElement, Styled, div, px};

use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme;
use akort_ui_session::design_gates;
use akort_ui_session::session::{DesktopSession, PlanSubView};
use canvas::render_canvas;
use dag::layout_plan_dag_from_snapshot;
use findings::render_findings_view;
use land::render_land_lane_view;
use list::render_list;
use ownership::render_ownership_view;
use summary::compute_plan_summary_with_dag;
use toolbar::{render_plan_summary_strip, render_toolbar};

pub use badges::{PlanBadgeKind, PlanNodeBadge, node_wave4_badges};
pub use camera::plan_canvas_viewport;
pub use card::dag_card_border_color;
pub use summary::PLAN_SUMMARY_STRIP_H;

const PLAN_CARD_W: f32 = 220.0;
const PLAN_CARD_H: f32 = 112.0;
const PLAN_COL_GAP: f32 = 72.0;
const PLAN_ROW_GAP: f32 = 36.0;
const PLAN_FOOTER_H: f32 = 44.0;
const PLAN_FIT_PADDING: f32 = 24.0;
/// Height kept clear below the fitted graph for the legend and zoom controls.
const PLAN_FIT_BOTTOM: f32 = 44.0;
const PLAN_MAX_ROW_SPREAD: f32 = 1.6;
const PLAN_DOT_PITCH: f32 = 20.0;
const PLAN_ZOOM_STEP: f32 = 1.25;

/// The Plan of the active mission.
pub fn render_plan(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_plan_for_mission(session, &session.active_mission_id, layout, cx)
}

/// The Plan of `mission_id`, whichever mission is active.
pub fn render_plan_for_mission(
    session: &DesktopSession,
    mission_id: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let mut dag =
        layout_plan_dag_from_snapshot(&session.snapshot.plan_nodes, &session.snapshot.plan_edges);
    let (vp_w, vp_h, _) = plan_canvas_viewport(layout);
    dag.spread_rows(vp_w, vp_h - PLAN_FIT_BOTTOM);
    let gate_list = design_gates::watch(session, mission_id, cx);
    let summary = compute_plan_summary_with_dag(&session.snapshot, mission_id, &dag);
    pipelining::watch(session, mission_id, cx);
    let body = match session.plan_sub_view {
        PlanSubView::Canvas => {
            let canvas = render_canvas(session, mission_id, layout, &dag, &summary, bump, cx);
            pipelining::over_canvas(session, mission_id, layout, canvas, cx)
        }
        PlanSubView::List => {
            let list = render_list(session, mission_id, &dag, &summary, bump, cx);
            pipelining::beside_list(session, mission_id, layout, list, cx)
        }
        PlanSubView::Findings => render_findings_view(session, bump, cx),
        PlanSubView::LandLane => render_land_lane_view(session, bump, cx),
        PlanSubView::Ownership => render_ownership_view(session, bump, cx),
    };
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(render_toolbar(session, &summary, bump, cx))
        .child(render_plan_summary_strip(&summary, &gate_list, bump, cx))
        .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(body))
        .into_any_element()
}

#[cfg(test)]
mod design_gate_tests;
#[cfg(test)]
mod source_tests;
