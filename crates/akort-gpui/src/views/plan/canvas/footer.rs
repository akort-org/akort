//! Canvas footer: conflict or counts, and the run actions.

use gpui::{
    AnyElement, Context, Div, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div,
    px,
};

use crate::session::{DesktopSession, PlanSubView};
use crate::theme::AgentState;
use crate::views::plan::PLAN_FOOTER_H;
use crate::views::plan::labels::plan_node_title_by_id;
use crate::views::plan::locks::file_lock_conflicts;
use crate::views::plan::summary::PlanSummaryStrip;
use crate::{components, theme};

pub(super) fn render_canvas_footer(
    session: &DesktopSession,
    summary: &PlanSummaryStrip,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let conflicts = file_lock_conflicts(session.snapshot.file_locks.values());
    let primary_conflict = conflicts.first();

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

    let mut footer_actions = div().flex().flex_row().items_center().gap(px(8.0));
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
    let run_ready_btn: AnyElement = if summary.total_nodes == 0 {
        components::disabled_cta(
            "plan-run-ready-disabled",
            "Run ready",
            "No plan nodes available to run",
        )
        .into_any_element()
    } else {
        components::primary_button("plan-run-ready", "Run ready")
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
