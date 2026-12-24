//! Verification and diff summary for the lane an agent owns, from snapshot data only.

use gpui::Div;

use super::message::inset;
use super::*;
use akort_ui_kit::components::Tone;
use akort_ui_session::pr_summary::{self, PrChecksSummary, PrDiffstat};
use akort_ui_session::session::PrSubTab;

/// The plan lane `agent_id` owns and its PR; lanes with a PR win over lanes without one.
pub(super) fn owned_lane<'a>(
    snapshot: &'a StoreSnapshot,
    agent_id: &str,
) -> Option<(&'a v1::PlanNode, Option<&'a v1::PullRequest>)> {
    if agent_id.is_empty() {
        return None;
    }
    snapshot
        .plan_nodes
        .values()
        .filter(|node| node.owner == agent_id)
        .map(|node| {
            let pr = snapshot
                .prs
                .values()
                .find(|pr| !pr.lane_id.is_empty() && pr.lane_id == node.id);
            (node, pr)
        })
        .max_by_key(|(_, pr)| pr.is_some())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Verification {
    pr_id: String,
    pr_label: String,
    diff: PrDiffstat,
    checks: PrChecksSummary,
    verdict: Option<(&'static str, Tone)>,
    blockers: u64,
    test_command: Option<String>,
}

fn verdict_pill(node: &v1::PlanNode, head_sha: &str) -> Option<(&'static str, Tone)> {
    let verdict = node
        .verdict
        .and_then(|raw| v1::Verdict::try_from(raw).ok())?;
    if node.reviewed_sha.as_deref() != Some(head_sha) {
        return Some(("Review outdated", Tone::Neutral));
    }
    Some(match verdict {
        v1::Verdict::Approve => ("Approved", Tone::Positive),
        v1::Verdict::RequestChanges => ("Changes requested", Tone::Warn),
        v1::Verdict::Reject => ("Rejected", Tone::Danger),
    })
}

fn summarize(snapshot: &StoreSnapshot, agent_id: &str) -> Option<Verification> {
    let (node, pr) = owned_lane(snapshot, agent_id)?;
    let pr = pr?;
    let pr_id = pr.r#ref.as_ref().map(|r| r.id.clone())?;
    let diff = pr_summary::compute_pr_diffstat(&snapshot.pr_changes(&pr_id));
    let head_checks: Vec<_> = snapshot
        .pr_checks(&pr_id)
        .into_iter()
        .filter(|check| check.head_sha == pr.head_sha)
        .collect();
    let checks = pr_summary::summarize_pr_checks(&head_checks);
    let verdict = verdict_pill(node, &pr.head_sha);
    if diff.file_count == 0 && checks.total == 0 && verdict.is_none() {
        return None;
    }
    let blockers = snapshot
        .lane_gates
        .get(&node.id)
        .filter(|gate| gate.head_sha == pr.head_sha)
        .map_or(0, |gate| gate.blocker_count);
    let test_command = pr_summary::project_pr_review_narrative(snapshot, Some(pr), &pr_id, None)
        .witnesses
        .into_iter()
        .find(|w| w.verified && w.matches_pr_head)
        .map(|w| w.test_command);
    let pr_label = if pr.number > 0 {
        format!("#{} {}", pr.number, pr.branch)
    } else {
        pr.branch.clone()
    };
    Some(Verification {
        pr_id,
        pr_label,
        diff,
        checks,
        verdict,
        blockers,
        test_command,
    })
}

pub(super) fn has_card(snapshot: &StoreSnapshot, agent_id: &str) -> bool {
    summarize(snapshot, agent_id).is_some()
}

fn checks_pill(checks: &PrChecksSummary) -> Option<(String, Tone)> {
    if checks.total == 0 {
        return None;
    }
    let (passed, total) = (checks.passed, checks.total);
    Some(if checks.failed > 0 {
        (
            format!("{} of {total} checks failed", checks.failed),
            Tone::Danger,
        )
    } else if checks.running + checks.pending > 0 {
        (format!("{passed} of {total} checks passed"), Tone::Info)
    } else {
        (format!("{passed} of {total} checks passed"), Tone::Positive)
    })
}

fn stat_pill(label: String, bump: f32) -> Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::BODY, label)
        .flex_none()
        .flex()
        .items_center()
        .h(px(22.0))
        .px(px(10.0))
        .rounded_full()
        .bg(theme::RAISED)
}

pub(super) fn render_verification_card(
    session: &DesktopSession,
    agent_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let summary = summarize(&session.snapshot, agent_id)?;
    let pill = |label: String, tone: Tone| components::state_pill(label, tone.fg(), tone.fill());
    let mut stats = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0));
    if summary.diff.file_count > 0 {
        let files = summary.diff.file_count;
        stats = stats
            .child(stat_pill(
                format!(
                    "+{} / −{} lines",
                    summary.diff.additions, summary.diff.deletions
                ),
                bump,
            ))
            .child(stat_pill(
                format!(
                    "{files} {} changed",
                    if files == 1 { "file" } else { "files" }
                ),
                bump,
            ));
    }
    if let Some((label, tone)) = checks_pill(&summary.checks) {
        stats = stats.child(pill(label, tone).h(px(22.0)));
    }
    if summary.blockers > 0 {
        let unit = if summary.blockers == 1 {
            "blocker"
        } else {
            "blockers"
        };
        stats = stats.child(stat_pill(format!("{} {unit}", summary.blockers), bump));
    }
    let has_stats = summary.diff.file_count > 0 || summary.checks.total > 0 || summary.blockers > 0;
    let detail = summary.test_command.unwrap_or(summary.pr_label);
    let pr_id = summary.pr_id;

    Some(inset(
        components::card()
            .id(SharedString::from(format!("verification-card-{pr_id}")))
            .debug_selector(|| "verification-card".to_owned())
            .w_full()
            .gap(px(12.0))
            .p(px(14.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .min_w_0()
                    .gap(px(8.0))
                    .child(components::icon("code-xml", 14.0, theme::WAITING_DOT))
                    .child(
                        components::title(
                            theme::size::NODE_TITLE + bump,
                            "Verification and diff summary",
                        )
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                    )
                    .children(
                        summary
                            .verdict
                            .map(|(label, tone)| pill(label.to_owned(), tone)),
                    ),
            )
            .children(has_stats.then_some(stats))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .min_w_0()
                    .gap(px(12.0))
                    .child(
                        components::mono(theme::size::MONO_LOG + bump, theme::TERTIARY, detail)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        components::ghost_button(
                            SharedString::from(format!("verification-view-diff-{pr_id}")),
                            "View diff",
                        )
                        .h(px(24.0))
                        .text_color(theme::WAITING_DOT)
                        .child(components::icon("arrow-right", 13.0, theme::WAITING_DOT))
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                s.selected_pr_id = pr_id.clone();
                                s.pr_sub_tab = PrSubTab::Changes;
                                s.set_tab(PanelTab::Prs, cx);
                            },
                        )),
                    ),
            ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane_snapshot() -> StoreSnapshot {
        let mut snapshot = StoreSnapshot::default();
        Arc::make_mut(&mut snapshot.plan_nodes).insert(
            "node-a".to_owned(),
            v1::PlanNode {
                id: "node-a".to_owned(),
                owner: "agent-a".to_owned(),
                verdict: Some(v1::Verdict::Approve as i32),
                reviewed_sha: Some("sha-1".to_owned()),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snapshot.prs).insert(
            "pr-1".to_owned(),
            v1::PullRequest {
                r#ref: Some(v1::Ref {
                    id: "pr-1".to_owned(),
                    ..Default::default()
                }),
                number: 7,
                lane_id: "node-a".to_owned(),
                branch: "feat/a".to_owned(),
                head_sha: "sha-1".to_owned(),
                ..Default::default()
            },
        );
        snapshot
    }

    #[test]
    fn card_needs_real_lane_data_for_this_agent() {
        let mut snapshot = lane_snapshot();
        assert_eq!(summarize(&StoreSnapshot::default(), "agent-a"), None);
        assert_eq!(summarize(&snapshot, "agent-b"), None);
        assert_eq!(summarize(&snapshot, ""), None);
        let summary = summarize(&snapshot, "agent-a").expect("reviewed lane with a PR");
        assert_eq!(summary.pr_label, "#7 feat/a");
        assert_eq!(summary.verdict, Some(("Approved", Tone::Positive)));
        assert_eq!(checks_pill(&summary.checks), None);

        let nodes = Arc::make_mut(&mut snapshot.plan_nodes);
        nodes.get_mut("node-a").unwrap().verdict = None;
        assert_eq!(summarize(&snapshot, "agent-a"), None);
    }

    #[test]
    fn verdict_and_checks_only_count_for_the_current_head() {
        let mut snapshot = lane_snapshot();
        let check = |sha: &str, status: v1::CheckStatus| v1::PrCheck {
            pr_id: "pr-1".to_owned(),
            name: "unit".to_owned(),
            status: Some(status as i32),
            head_sha: sha.to_owned(),
            ..Default::default()
        };
        let checks = Arc::make_mut(&mut snapshot.pr_checks);
        checks.insert("old".to_owned(), check("sha-0", v1::CheckStatus::Failure));
        checks.insert("new".to_owned(), check("sha-1", v1::CheckStatus::Success));
        let summary = summarize(&snapshot, "agent-a").unwrap();
        assert_eq!(
            checks_pill(&summary.checks),
            Some(("1 of 1 checks passed".to_owned(), Tone::Positive))
        );

        let prs = Arc::make_mut(&mut snapshot.prs);
        prs.get_mut("pr-1").unwrap().head_sha = "sha-2".to_owned();
        let summary = summarize(&snapshot, "agent-a").unwrap();
        assert_eq!(summary.verdict, Some(("Review outdated", Tone::Neutral)));
        assert_eq!(summary.checks.total, 0);
    }
}
