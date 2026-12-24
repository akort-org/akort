//! Plan list view.

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder as _, px,
};

use super::card::{node_notes, node_status};
use super::dag::PlanDagLayout;
use super::labels::{plan_kind_label, plan_node_title, plan_node_title_by_id};
use super::page::{page_body, page_scroll};
use super::pipelining;
use super::summary::PlanSummaryStrip;
use super::ui_state::{
    cached_milestones_for_session, ensure_milestones_fetched, next_compaction_milestone_id,
    plan_ui_state,
};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, ReceiptOutcome, classify_receipt};

pub(super) fn render_list(
    session: &DesktopSession,
    mission_id: &str,
    dag: &PlanDagLayout,
    summary: &PlanSummaryStrip,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut buckets: Vec<Vec<&v1::PlanNode>> = vec![Vec::new(); summary.phase_groups.len()];
    for placed in &dag.nodes {
        if let (Some(slot), Some(node)) = (
            buckets.get_mut(placed.layer),
            session.snapshot.plan_nodes.get(&placed.id),
        ) {
            slot.push(node);
        }
    }
    let mut rows = div().flex().flex_col().gap(px(20.0));
    for group in &summary.phase_groups {
        let phase_nodes = buckets.get(group.layer).cloned().unwrap_or_default();
        if phase_nodes.is_empty() {
            continue;
        }
        let last = phase_nodes.len() - 1;
        let mut table = components::card().flex_none();
        for (index, node) in phase_nodes.into_iter().enumerate() {
            let badges = pipelining::list_badges(mission_id, &node.id, bump, cx);
            let row = list_row(session, node, badges, index == 0, index == last, bump, cx);
            table = table.child(row);
        }
        rows = rows.child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::section_label(group.label.clone()))
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::TERTIARY,
                            format!("{} of {} done", group.done_count, group.node_count),
                        )),
                )
                .child(table),
        );
    }

    ensure_milestones_fetched(session, cx);
    let live_milestones = cached_milestones_for_session(session);
    let approved_count = session
        .snapshot
        .plan_nodes
        .values()
        .filter(|n| n.verdict == Some(v1::Verdict::Approve as i32))
        .count();
    let (compaction_title, compaction_subtitle) = if let Some(latest) = live_milestones.last() {
        (
            format!("{} · {} archived", latest.title, latest.archived_count),
            format!(
                "Boundary {} · {} live blockers.",
                plan_node_title_by_id(session, &latest.boundary_node_id),
                latest.live_blocker_count
            ),
        )
    } else if approved_count > 0 {
        (
            format!("{approved_count} verified steps"),
            "Fold finished steps into one milestone summary.".to_owned(),
        )
    } else {
        (
            "No verified steps yet".to_owned(),
            "Finished steps can be folded into a milestone once they are approved.".to_owned(),
        )
    };
    let next_milestone_id = next_compaction_milestone_id(&live_milestones);
    let compact_btn: AnyElement = if approved_count == 0 {
        components::disabled_cta(
            "plan-compact-interior-disabled",
            "Fold verified steps",
            "No approved steps to fold yet",
        )
        .into_any_element()
    } else {
        components::secondary_button("plan-compact-interior", "Fold verified steps")
            .on_click(cx.listener(move |session, _, _, cx| {
                let selection = session
                    .snapshot
                    .plan_nodes
                    .values()
                    .filter(|n| n.verdict == Some(v1::Verdict::Approve as i32))
                    .map(|n| v1::NodeRevisionPrecondition {
                        node_id: n.id.clone(),
                        expected_revision: n.revision,
                    })
                    .collect();
                let rpc = session.store.compact_plan(&next_milestone_id, selection);
                let handle = session.rt.spawn(rpc);
                cx.spawn(async move |this, cx| {
                    let outcome = handle.await;
                    this.update(cx, |session, cx| {
                        match outcome {
                            Ok(Ok(receipt)) => match classify_receipt("compact plan", &receipt) {
                                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                                    session.last_error = None;
                                    session.push_info_toast("Folded verified steps", None, cx);
                                }
                                ReceiptOutcome::Rejected(msg) | ReceiptOutcome::Failed(msg) => {
                                    session.last_error = Some(msg.clone());
                                    session.push_error_toast(msg, None, cx);
                                }
                            },
                            Ok(Err(err)) => {
                                let msg = format!("compact plan: {err}");
                                session.last_error = Some(msg.clone());
                                session.push_error_toast(msg, None, cx);
                            }
                            Err(join) => {
                                let msg = format!("compact plan: {join}");
                                session.last_error = Some(msg.clone());
                                session.push_error_toast(msg, None, cx);
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }))
            .into_any_element()
    };

    if session.snapshot.plan_nodes.is_empty() {
        return components::empty_state(
            "workflow",
            "No plan yet",
            "Steps appear here once the lead agent drafts a plan.",
        )
        .into_any_element();
    }

    let compaction_bar = components::card()
        .flex_none()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .p(px(14.0))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(2.0))
                .child(components::title(
                    theme::size::NODE_TITLE + bump,
                    compaction_title,
                ))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    compaction_subtitle,
                )),
        )
        .child(compact_btn);

    page_scroll("plan-list-scroll")
        .child(page_body().child(rows).child(compaction_bar))
        .into_any_element()
}

fn list_row(
    session: &DesktopSession,
    node: &v1::PlanNode,
    pipelining_badges: Option<AnyElement>,
    first: bool,
    last: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let small = theme::size::CHROME_SMALL + bump;
    let owner_id = node.owner.clone();
    let row_node_id = node.id.clone();
    let owner_name = session
        .agent(&node.owner)
        .map_or(node.owner.as_str(), |a| a.title.as_str())
        .to_owned();
    let notes = node_notes(session, node);
    let adopt_btn =
        (!node.owner.is_empty() && session.plan_adoption(&node.id).is_none()).then(|| {
            let adopt_node = node.id.clone();
            let adopt_owner = node.owner.clone();
            components::ghost_button(
                SharedString::from(format!("plan-list-adopt-{}", node.id)),
                "Adopt",
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
            )
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                session.adopt_agent(&adopt_node, &adopt_owner, cx);
            }))
        });
    div()
        .id(SharedString::from(format!("plan-list-row-{}", node.id)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .min_h(px(48.0))
        .px(px(14.0))
        .py(px(8.0))
        .when(!last, |row| row.border_b_1().border_color(theme::HAIRLINE))
        .when(first, |row| row.rounded_t(px(theme::radius::CARD - 1.0)))
        .when(last, |row| row.rounded_b(px(theme::radius::CARD - 1.0)))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .on_click(cx.listener(move |session, _, _, cx| {
            plan_ui_state().lock().select_node(&row_node_id);
            session.open_agent_inline_by_id(&owner_id, cx);
        }))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(1.0))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, plan_node_title(node))
                        .truncate(),
                )
                .child(
                    components::text(
                        small,
                        theme::TERTIARY,
                        if notes.is_empty() {
                            plan_kind_label(node.kind).to_owned()
                        } else {
                            format!("{} · {notes}", plan_kind_label(node.kind))
                        },
                    )
                    .truncate(),
                ),
        )
        .child(components::text(small, theme::MUTED, owner_name).flex_none())
        .children(adopt_btn)
        .children(pipelining_badges)
        .child(node_status(session, node).pill(bump).flex_none())
}
