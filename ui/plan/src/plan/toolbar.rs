//! Plan toolbar and progress line.

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};

use super::summary::{PLAN_SUMMARY_STRIP_H, PlanSummaryStrip, plan_revision};
use super::ui_state::cached_milestones_for_session;
use akort_ui_kit::components;
use akort_ui_kit::layout;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::design_gates::{GateList, GateLoad};
use akort_ui_session::session::{DesktopSession, PlanSubView};

pub(super) fn render_plan_summary_strip(
    summary: &PlanSummaryStrip,
    gate_list: &GateList,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let small = theme::size::CHROME_SMALL + bump;
    let done = summary.completed_nodes;
    let total = summary.total_nodes;
    let fraction = if total == 0 {
        0.0
    } else {
        done as f32 / total as f32
    };
    let mut notes: Vec<String> = Vec::new();
    for (count, label) in [
        (summary.design_gates_pending, "waiting for design"),
        (summary.live_adoptions, "adopted"),
        (summary.active_cross_read_grants, "sharing threads"),
    ] {
        if count > 0 {
            notes.push(format!("{count} {label}"));
        }
    }
    if gate_list.stale {
        notes.push("updating".to_owned());
    }
    if matches!(gate_list.load, GateLoad::Failed(_)) {
        notes.push("design gates unavailable".to_owned());
    }

    let follow_ups = (summary.untriaged_followups > 0).then(|| {
        let noun = if summary.untriaged_followups == 1 {
            "follow-up"
        } else {
            "follow-ups"
        };
        components::text(
            small,
            AgentState::NeedsYou.color(),
            format!("{} {noun}", summary.untriaged_followups),
        )
        .id("plan-toolbar-followups")
        .flex()
        .flex_none()
        .items_center()
        .h(px(22.0))
        .px(px(6.0))
        .rounded(px(theme::radius::CHIP))
        .cursor_pointer()
        .hover(|s| s.bg(theme::STATUS_WARN))
        .tooltip(components::text_tooltip("Review and triage follow-ups"))
        .on_click(cx.listener(|session, _, _, cx| {
            session.plan_sub_view = PlanSubView::Findings;
            cx.notify();
        }))
    });

    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .h(px(PLAN_SUMMARY_STRIP_H))
        .px(px(14.0))
        .gap(px(10.0))
        .bg(theme::BG)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .overflow_hidden()
        .when(total > 0, |strip| {
            strip
                .child(
                    components::text(small, theme::MUTED, format!("{done} of {total} done"))
                        .flex_none(),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(96.0))
                        .child(components::progress_bar(
                            fraction,
                            AgentState::Running.color(),
                        )),
                )
        })
        .child(
            components::text(small, theme::TERTIARY, notes.join(" · "))
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .children(follow_ups)
        .into_any_element()
}

pub(super) fn render_toolbar(
    session: &DesktopSession,
    summary: &PlanSummaryStrip,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let text_size = theme::type_px(theme::size::CHROME_SMALL, bump);
    let rev = plan_revision(&session.snapshot);
    let milestones = cached_milestones_for_session(session);
    let verified_label = if let Some(latest) = milestones.last() {
        format!("{} · {} archived", latest.title, latest.archived_count)
    } else {
        format!("{} verified", summary.completed_nodes)
    };

    let tabs = [
        (PlanSubView::Canvas, "Canvas"),
        (PlanSubView::List, "List"),
        (PlanSubView::Findings, "Findings"),
        (PlanSubView::LandLane, "Land"),
    ];
    let switcher = components::segmented(tabs.map(|(view, label)| {
        components::segment(
            ("plan-subview", view as usize),
            label,
            session.plan_sub_view == view,
        )
        .h(px(22.0))
        .text_size(text_size)
        .on_click(cx.listener(move |session, _, _, cx| {
            session.plan_sub_view = view;
            cx.notify();
        }))
    }));

    let quiet = |id: &'static str, label: String| {
        components::ghost_button(id, label)
            .h(px(24.0))
            .px(px(8.0))
            .text_size(text_size)
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(layout::PANEL_TOOLBAR_H))
        .px(px(12.0))
        .gap(px(12.0))
        .bg(theme::BG)
        .overflow_hidden()
        .child(switcher)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .child(
                    quiet("plan-toolbar-delta", "Review changes".to_owned())
                        .tooltip(components::text_tooltip(format!("Plan revision {rev}")))
                        .on_click(cx.listener(|session, _, _, cx| {
                            session.plan_sub_view = PlanSubView::List;
                            cx.notify();
                        })),
                )
                .child(
                    quiet("plan-toolbar-ownership", verified_label)
                        .tooltip(components::text_tooltip("Open file locks and worktrees"))
                        .on_click(cx.listener(|session, _, _, cx| {
                            session.plan_sub_view = PlanSubView::Ownership;
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}
