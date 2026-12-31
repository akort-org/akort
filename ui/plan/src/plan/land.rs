//! Landing view and its action bar.

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::PLAN_FOOTER_H;
use super::badges::{PlanBadgeKind, node_wave4_badges};
use super::findings::render_follow_ups_section;
use super::followup::build_followup_assignment;
use super::labels::plan_node_title_by_id;
use super::page::{page_body, page_scroll};
use super::readiness::{
    associated_pr_for_lane, lane_untriaged_count, plan_land_readiness, resolve_active_plan_lane_id,
    resolve_lane_head_sha,
};
use super::ui_state::{ensure_plan_lane_gate_fetched, ensure_pr_checks_fetched, plan_ui_state};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::{
    DesktopSession, Failure, PanelTab, PrSubTab, ReceiptOutcome, classify_receipt,
};

pub(super) fn render_land_lane_view(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (selected_lane_id, selected_finding_id) = {
        let st = plan_ui_state().lock();
        (st.selected_lane_id.clone(), st.selected_finding_id.clone())
    };
    let active_lane = resolve_active_plan_lane_id(
        &session.snapshot,
        selected_lane_id.as_deref(),
        session.selected_agent_id.as_deref(),
        &session.selected_pr_id,
    );
    if let Some(ref lane_id) = active_lane {
        ensure_plan_lane_gate_fetched(session, lane_id, cx);
    }
    let linked_pr = active_lane
        .as_deref()
        .and_then(|id| associated_pr_for_lane(&session.snapshot, id));
    let linked_pr_id = linked_pr
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.id.clone())
        .unwrap_or_default();
    if !linked_pr_id.is_empty() {
        ensure_pr_checks_fetched(session, &linked_pr_id, cx);
    }
    let pr_checks: Vec<v1::PrCheck> = if linked_pr_id.is_empty() {
        Vec::new()
    } else {
        plan_ui_state()
            .lock()
            .pr_checks_cache
            .get(&linked_pr_id)
            .map(|(_, rows)| rows.clone())
            .unwrap_or_default()
    };

    let lane_title = active_lane
        .as_deref()
        .map(|id| plan_node_title_by_id(session, id))
        .unwrap_or_else(|| "No lane selected".to_owned());
    let untriaged = active_lane
        .as_deref()
        .map_or(0, |id| lane_untriaged_count(session, id));
    let gate = active_lane
        .as_deref()
        .and_then(|id| session.snapshot.lane_gates.get(id));
    let head_sha = active_lane
        .as_deref()
        .and_then(|id| resolve_lane_head_sha(&session.snapshot, id));
    let failed_checks = pr_checks
        .iter()
        .filter(|c| c.status == Some(v1::CheckStatus::Failure as i32))
        .count();
    let passed_checks = pr_checks
        .iter()
        .filter(|c| c.status == Some(v1::CheckStatus::Success as i32))
        .count();

    let (verify_status, verify_ok) = if failed_checks > 0 {
        (format!("{passed_checks}/{} passed", pr_checks.len()), false)
    } else if let Some(g) = gate {
        if g.eligible && g.blocker_count == 0 {
            ("Pass".to_owned(), true)
        } else if g.blocker_count > 0 {
            (format!("{} blocked", g.blocker_count), false)
        } else {
            ("Blocked".to_owned(), false)
        }
    } else {
        ("Unverified".to_owned(), false)
    };
    let (triage_status, triage_ok) = if active_lane.is_none() {
        ("Unbound", false)
    } else if untriaged > 0 {
        ("Blocked", false)
    } else {
        ("Cleared", true)
    };

    let stages = [
        ("Verify", verify_status, verify_ok),
        ("Triage", triage_status.to_owned(), triage_ok),
        ("Merge", "Pending".to_owned(), false),
        ("Queue", "Pending".to_owned(), false),
        ("Cleanup", "Pending".to_owned(), false),
    ];

    let head_badge = match (linked_pr, head_sha.as_deref()) {
        (Some(pr), Some(sha)) => format!("PR #{} · head {sha}", pr.number),
        (Some(pr), None) => format!("PR #{} · head pending", pr.number),
        (None, Some(sha)) => format!("head {sha}"),
        (None, None) => "No linked PR".to_owned(),
    };

    let lane_notes = active_lane
        .as_deref()
        .and_then(|id| session.snapshot.plan_nodes.get(id))
        .map(|node| {
            node_wave4_badges(&session.snapshot, node)
                .into_iter()
                .filter(|badge| {
                    matches!(
                        badge.kind,
                        PlanBadgeKind::AdoptAgent | PlanBadgeKind::CrossReadGrant
                    )
                })
                .map(|badge| badge.label)
                .collect::<Vec<_>>()
                .join(" · ")
        })
        .unwrap_or_default();

    let header = components::card()
        .flex_none()
        .gap(px(14.0))
        .p(px(16.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(
                    components::heading(theme::size::HEADING + bump, lane_title)
                        .min_w_0()
                        .truncate(),
                )
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::TERTIARY,
                        lane_notes,
                    )
                    .flex_1()
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, head_badge)
                        .flex_none(),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .children(stages.into_iter().map(|(name, status, ok)| {
                    components::sub_card()
                        .flex_1()
                        .gap(px(2.0))
                        .px(px(12.0))
                        .py(px(9.0))
                        .child(components::title(theme::size::CHROME_SMALL + bump, name))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                if ok {
                                    AgentState::Running.color()
                                } else {
                                    theme::TERTIARY
                                },
                                status,
                            )
                            .truncate(),
                        )
                })),
        );

    div()
        .flex()
        .flex_col()
        .size_full()
        .child(
            div().flex_1().min_h_0().flex().flex_col().child(
                page_scroll("plan-land-lane-scroll").child(
                    page_body()
                        .child(header)
                        .child(render_verification_failure_card(
                            session,
                            active_lane.as_deref(),
                            selected_finding_id.as_deref(),
                            &pr_checks,
                            bump,
                            cx,
                        ))
                        .child(render_follow_ups_section(session, bump, cx)),
                ),
            ),
        )
        .child(render_land_lane_bar(session, bump, cx))
        .into_any_element()
}

pub(super) fn render_verification_failure_card(
    session: &DesktopSession,
    lane_id: Option<&str>,
    selected_finding_id: Option<&str>,
    pr_checks: &[v1::PrCheck],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let readiness = plan_land_readiness(&session.snapshot, lane_id);
    let land_eligible = readiness.is_ok();
    let assignment =
        build_followup_assignment(&session.snapshot, lane_id, selected_finding_id, pr_checks);
    let assigned = lane_id.is_some_and(|id| plan_ui_state().lock().assigned_lanes.contains(id));

    let assign_button: AnyElement = match &assignment {
        Ok(target) => {
            let label = format!("Assign to {}", target.owner_title);
            let thread_id = target.thread_id.clone();
            let message = target.message.clone();
            let assign_lane = target.lane_id.clone();
            let owner_title = target.owner_title.clone();
            let btn = if land_eligible {
                components::secondary_button("land-assign-followup", label)
            } else {
                components::primary_button("land-assign-followup", label)
            };
            btn.on_click(cx.listener(move |session, _, _, cx| {
                let rpc = session.store.enter_message(&thread_id, &message);
                let handle = session.rt.spawn(rpc);
                let lane_key = assign_lane.clone();
                let owner_name = owner_title.clone();
                cx.spawn(async move |this, cx| {
                    let outcome = handle.await;
                    this.update(cx, |session, cx| {
                        match outcome {
                            Ok(Ok(receipt)) => match classify_receipt("assign follow-up", &receipt)
                            {
                                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                                    plan_ui_state().lock().assigned_lanes.insert(lane_key);
                                    session.clear_last_error();
                                }
                                ReceiptOutcome::Rejected(msg) | ReceiptOutcome::Failed(msg) => {
                                    session.report_failure(
                                        Failure::action(
                                            format!("assign to {owner_name}: {msg}"),
                                            None,
                                        ),
                                        cx,
                                    );
                                }
                            },
                            Ok(Err(error)) => {
                                session.report_failure(
                                    Failure::action(
                                        format!("assign to {owner_name}: {error}"),
                                        None,
                                    ),
                                    cx,
                                );
                            }
                            Err(join) => {
                                session.report_failure(
                                    Failure::action(
                                        format!("assign to {owner_name}: {join}"),
                                        None,
                                    ),
                                    cx,
                                );
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }))
            .into_any_element()
        }
        Err(reason) => components::disabled_cta(
            "land-assign-followup-disabled",
            "Assign follow-up",
            reason.clone(),
        )
        .into_any_element(),
    };

    let retry_button: AnyElement = if let Some(id) = lane_id {
        let retry_lane = id.to_owned();
        components::secondary_button("land-retry-verification", "Retry verification")
            .on_click(cx.listener(move |session, _, _, cx| {
                session.run_ready_lanes(vec![retry_lane.clone()], cx);
            }))
            .into_any_element()
    } else {
        components::disabled_cta(
            "land-retry-verification-disabled",
            "Retry verification",
            "Select a plan lane to retry verification.",
        )
        .into_any_element()
    };

    let mut right_actions = div().flex().flex_row().items_center().gap(px(8.0));
    if assigned && let Ok(ref target) = assignment {
        right_actions = right_actions.child(
            components::state_pill(
                format!("Assigned to {}", target.owner_title),
                AgentState::Running.color(),
                AgentState::Running.fill(),
            )
            .id("land-assigned-badge"),
        );
    }
    right_actions = right_actions.child(assign_button).child(retry_button);

    let (badge_label, subject_text, detail_text, is_failure) = match &assignment {
        Ok(target) => (
            "Needs a fix",
            target.subject_label.clone(),
            target.detail_line.clone(),
            !land_eligible,
        ),
        Err(reason) => match &readiness {
            Ok(target) => (
                "Ready to land",
                target.lane_title.clone(),
                format!(
                    "All checks and follow-ups passed at head {}.",
                    target.head_sha
                ),
                false,
            ),
            Err(blocker) => ("Not ready", blocker.clone(), reason.clone(), true),
        },
    };

    let tone = if is_failure {
        AgentState::Failed
    } else {
        AgentState::Running
    };
    components::card()
        .flex_none()
        .gap(px(12.0))
        .p(px(16.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(components::state_pill(
                    badge_label,
                    tone.color(),
                    tone.fill(),
                ))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, subject_text)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            components::text(theme::size::NODE_TITLE + bump, theme::BODY, detail_text)
                .line_height(px(20.0 + bump)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    components::secondary_button("land-open-report", "Open report").on_click(
                        cx.listener(|session, _, _, cx| {
                            session.pr_sub_tab = PrSubTab::Checks;
                            session.set_tab(PanelTab::Prs, cx);
                        }),
                    ),
                )
                .child(right_actions),
        )
        .into_any_element()
}

pub(super) fn render_land_lane_bar(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let selected_lane_id = plan_ui_state().lock().selected_lane_id.clone();
    let active_lane = resolve_active_plan_lane_id(
        &session.snapshot,
        selected_lane_id.as_deref(),
        session.selected_agent_id.as_deref(),
        &session.selected_pr_id,
    );
    if let Some(ref lane_id) = active_lane {
        ensure_plan_lane_gate_fetched(session, lane_id, cx);
    }

    let readiness = plan_land_readiness(&session.snapshot, active_lane.as_deref());
    let eligible = readiness.is_ok();
    let status_copy = match &readiness {
        Ok(target) => format!(
            "Ready to land {} at {}.",
            target.lane_title, target.head_sha
        ),
        Err(reason) => reason.clone(),
    };

    let land_button = match readiness {
        Ok(target) => components::primary_button("plan-land-lane-cta", "Land")
            .on_click(cx.listener(move |session, _, _, cx| {
                session.land_lane(&target.lane_id, &target.head_sha, cx);
            }))
            .into_any_element(),
        Err(reason) => {
            components::disabled_cta("plan-land-lane-disabled", "Land", reason).into_any_element()
        }
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(PLAN_FOOTER_H + 4.0))
        .px(px(14.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(components::text(
            theme::size::CHROME + bump,
            if eligible {
                AgentState::Running.color()
            } else {
                theme::BODY
            },
            status_copy,
        ))
        .child(land_button)
        .into_any_element()
}
