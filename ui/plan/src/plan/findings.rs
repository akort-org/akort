//! Follow-ups and findings.

use gpui::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};

use super::labels::{disposition_label, follow_up_kind_label, plan_node_title_by_id};
use super::land::render_land_lane_bar;
use super::page::{page_body, page_scroll, section};
use super::ui_state::plan_ui_state;
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::DesktopSession;

pub(super) fn render_findings_view(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let nothing = follow_up_findings(session).is_empty() && plan_findings_list(session).is_empty();
    let body = if nothing {
        components::empty_state(
            "clipboard-check",
            "Nothing to triage",
            "Review findings and follow-ups for this plan show up here.",
        )
        .into_any_element()
    } else {
        page_scroll("plan-findings-scroll")
            .child(
                page_body()
                    .child(render_follow_ups_section(session, bump, cx))
                    .child(render_plan_findings_section(session, bump)),
            )
            .into_any_element()
    };
    div()
        .flex()
        .flex_col()
        .size_full()
        .child(div().flex_1().min_h_0().flex().flex_col().child(body))
        .child(render_land_lane_bar(session, bump, cx))
        .into_any_element()
}

pub(super) fn render_follow_ups_section(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let follow_ups = follow_up_findings(session);
    if follow_ups.is_empty() {
        return div().into_any_element();
    }
    let untriaged = follow_ups
        .iter()
        .filter(|f| f.disposition.is_none() && f.state != Some(v1::FindingState::Resolved as i32))
        .count();
    let selected = plan_ui_state().lock().selected_finding_id.clone();

    section("Follow-ups")
        .children(
            follow_ups
                .into_iter()
                .map(|finding| follow_up_card(session, finding, selected.as_deref(), bump, cx)),
        )
        .when(untriaged == 0, |col| {
            col.child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "All follow-ups are triaged.",
            ))
        })
        .into_any_element()
}

fn follow_up_card(
    session: &DesktopSession,
    finding: &v1::Finding,
    selected_finding: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let id = finding
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let is_selected = selected_finding == Some(id.as_str());
    let select_id = id.clone();
    let select_lane = finding.lane_id.clone();
    let confirmed = finding
        .disposition
        .and_then(|d| v1::TriageDisposition::try_from(d).ok());
    let (label, tone) = match (confirmed, session.snapshot.pending_triage(&id)) {
        (Some(disp), _) => (disposition_label(disp).to_owned(), AgentState::Running),
        (None, Some(disp)) => (format!("{}…", disposition_label(disp)), AgentState::Waiting),
        (None, None) => ("To triage".to_owned(), AgentState::NeedsYou),
    };

    let actions = [
        ("Fix now", v1::TriageDisposition::FixNow, None),
        ("Bind lane", v1::TriageDisposition::BoundLane, None),
        (
            "Defer",
            v1::TriageDisposition::Deferred,
            Some("deferred in review"),
        ),
        ("Spawn hotfix", v1::TriageDisposition::HotfixSpawned, None),
    ];
    let mut btn_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0));
    for (idx, (label, disp, reason)) in actions.into_iter().enumerate() {
        let finding_id = id.clone();
        let reason_owned = reason.map(str::to_owned);
        let btn = components::secondary_button(
            SharedString::from(format!("triage-btn-{id}-{idx}")),
            label,
        );
        let btn = if confirmed == Some(disp) {
            btn.bg(theme::TINT)
                .border_color(theme::BORDER_PRIMARY)
                .text_color(theme::INK)
        } else {
            btn
        };
        btn_row = btn_row.child(btn.on_click(cx.listener(move |session, _, _, cx| {
            session.triage_follow_up(&finding_id, disp, reason_owned.clone(), cx);
        })));
    }

    let (fill, edge) = if is_selected {
        (theme::TINT, theme::BORDER_PRIMARY)
    } else if confirmed.is_none() {
        (theme::PANEL, theme::BORDER_AMBER)
    } else {
        (theme::PANEL, theme::CARD_EDGE)
    };
    let sha: String = finding.reviewed_sha.chars().take(7).collect();
    components::card()
        .flex_none()
        .id(SharedString::from(format!("plan-followup-card-{id}")))
        .gap(px(10.0))
        .p(px(14.0))
        .bg(fill)
        .border_color(edge)
        .cursor_pointer()
        .on_click(cx.listener(move |_session, _, _, cx| {
            let mut st = plan_ui_state().lock();
            st.selected_finding_id = Some(select_id.clone());
            if !select_lane.is_empty() {
                st.selected_lane_id = Some(select_lane.clone());
            }
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        format!(
                            "{} · {}",
                            follow_up_kind_label(finding.kind),
                            plan_node_title_by_id(session, &finding.lane_id)
                        ),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, sha)
                        .flex_1(),
                )
                .child(components::state_pill(label, tone.color(), tone.fill())),
        )
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::INK,
                finding.summary.clone(),
            )
            .line_height(px(20.0 + bump)),
        )
        .child(btn_row)
}

fn render_plan_findings_section(session: &DesktopSession, bump: f32) -> AnyElement {
    let findings = plan_findings_list(session);
    if findings.is_empty() {
        return div().into_any_element();
    }
    let last = findings.len() - 1;
    let mut table = components::card().flex_none();
    for (index, finding) in findings.into_iter().enumerate() {
        let (severity, tone) = match finding
            .severity
            .and_then(|s| v1::Severity::try_from(s).ok())
        {
            Some(v1::Severity::P0) => ("Critical", components::Tone::Danger),
            Some(v1::Severity::P1) => ("Major", components::Tone::Warn),
            _ => ("Minor", components::Tone::Neutral),
        };
        let disposition = finding
            .disposition
            .and_then(|d| v1::TriageDisposition::try_from(d).ok())
            .map_or("To triage", disposition_label);
        table = table.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .min_h(px(44.0))
                .px(px(14.0))
                .py(px(8.0))
                .when(index < last, |row| {
                    row.border_b_1().border_color(theme::HAIRLINE)
                })
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .w(px(76.0))
                        .child(components::state_pill(severity, tone.fg(), tone.fill())),
                )
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        theme::BODY,
                        finding.summary.clone(),
                    )
                    .flex_1()
                    .min_w_0(),
                )
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::TERTIARY,
                        format!(
                            "{} · {disposition}",
                            plan_node_title_by_id(session, &finding.lane_id)
                        ),
                    )
                    .flex_none(),
                ),
        );
    }
    section("Findings").child(table).into_any_element()
}

fn plan_findings_list(session: &DesktopSession) -> Vec<&v1::Finding> {
    let mut out: Vec<&v1::Finding> = session
        .snapshot
        .findings
        .values()
        .filter(|f| f.severity.is_some())
        .collect();
    out.sort_by_key(|f| f.severity.unwrap_or(99));
    out
}

fn follow_up_findings(session: &DesktopSession) -> Vec<&v1::Finding> {
    session
        .snapshot
        .findings
        .values()
        .filter(|f| f.kind.is_some())
        .collect()
}
