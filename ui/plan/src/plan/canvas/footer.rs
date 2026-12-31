//! Canvas footer: conflict or counts, and the run actions.

use gpui::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::plan::PLAN_FOOTER_H;
use crate::plan::labels::plan_node_title_by_id;
use crate::plan::locks::file_lock_conflicts;
use crate::plan::summary::PlanSummaryStrip;
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::design_gates;
use akort_ui_session::session::{DesktopSession, PlanSubView};

pub(super) fn render_canvas_footer(
    session: &DesktopSession,
    summary: &PlanSummaryStrip,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let conflicts = file_lock_conflicts(session.snapshot.file_locks.values());
    let primary_conflict = conflicts.first();
    let mission_id = session.active_mission_id.clone();
    let blocked = design_gates::run_ready_blocked(&session.snapshot, &mission_id, cx);

    let footer_left = if let Some(conflict) = primary_conflict {
        let holder_names = conflict
            .holders
            .iter()
            .map(|id| plan_node_title_by_id(session, id))
            .collect::<Vec<_>>()
            .join(", ");
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(components::state_pill(
                "Conflict",
                AgentState::Failed.color(),
                AgentState::Failed.fill(),
            ))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::BODY,
                format!("{} is shared by {holder_names}.", conflict.path),
            ))
    } else if !blocked.is_empty() {
        let heading = design_gates::blocked_steps_heading(blocked.len());
        let titles = design_gates::blocked_steps_titles(&blocked);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .flex_1()
            .min_w_0()
            .child(components::state_pill(
                "Design gate",
                AgentState::NeedsYou.color(),
                AgentState::NeedsYou.fill(),
            ))
            .child(components::text(theme::size::CHROME + bump, theme::INK, heading).flex_none())
            .child(
                components::text(theme::size::CHROME + bump, theme::MUTED, titles)
                    .min_w_0()
                    .truncate(),
            )
    } else if summary.total_nodes == 0 {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::MUTED,
                "No plan nodes loaded yet.",
            ))
    } else {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::MUTED,
                format!(
                    "{} nodes · {} verified · {} file locks",
                    summary.total_nodes,
                    summary.completed_nodes,
                    session.snapshot.file_locks.len()
                ),
            ))
    };

    let mut footer_actions = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0));
    if primary_conflict.is_some() {
        footer_actions = footer_actions.child(
            components::secondary_button("plan-resolve-conflict", "Resolve conflict").on_click(
                cx.listener(|session, _, _, cx| {
                    session.plan_sub_view = PlanSubView::Ownership;
                    cx.notify();
                }),
            ),
        );
    } else {
        footer_actions = footer_actions.child(
            components::secondary_button("plan-open-ownership", "File locks").on_click(
                cx.listener(|session, _, _, cx| {
                    session.plan_sub_view = PlanSubView::Ownership;
                    cx.notify();
                }),
            ),
        );
    }
    if let Some(first) = blocked.first() {
        let first_node_id = first.node_id.clone();
        let review_mission_id = mission_id.clone();
        footer_actions = footer_actions.child(
            components::secondary_button("plan-open-design-review", "Open design review")
                .debug_selector(|| "plan-open-design-review".to_owned())
                .on_click(cx.listener(move |session, _, _, cx| {
                    design_gates::clear_run_ready_notice(&review_mission_id, cx);
                    crate::details::open_design_inspector(session, Some(first_node_id.clone()), cx);
                })),
        );
    }
    let run_ready_btn: AnyElement = if summary.total_nodes == 0 {
        components::disabled_cta(
            "plan-run-ready-disabled",
            "Run ready",
            "No plan nodes available to run",
        )
        .into_any_element()
    } else {
        components::primary_button("plan-run-ready", "Run ready")
            .debug_selector(|| "plan-run-ready".to_owned())
            .on_click(cx.listener(|session, _, _, cx| {
                session.run_ready_lanes(Vec::new(), cx);
            }))
            .into_any_element()
    };
    footer_actions = footer_actions.child(run_ready_btn);

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(PLAN_FOOTER_H))
        .px(px(14.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(footer_left)
        .child(footer_actions)
}
