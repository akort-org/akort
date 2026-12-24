//! Follow-ups tab: triage what the review left behind.

use super::ui::{PrContext, page, row, section_bar, tag};
use super::*;
use akort_ui_kit::components::Tone;

const ACTIONS: [(&str, v1::TriageDisposition, Option<&str>); 4] = [
    ("Fix now", v1::TriageDisposition::FixNow, None),
    ("Bind lane", v1::TriageDisposition::BoundLane, None),
    (
        "Defer",
        v1::TriageDisposition::Deferred,
        Some("deferred in PR review"),
    ),
    ("Spawn hotfix", v1::TriageDisposition::HotfixSpawned, None),
];

fn render_follow_up(
    ctx: &PrContext<'_>,
    finding: &v1::Finding,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id = finding
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let confirmed = finding
        .disposition
        .and_then(|d| v1::TriageDisposition::try_from(d).ok());
    let (status, tone) = match (confirmed, ctx.session.snapshot.pending_triage(&id)) {
        (Some(d), _) => (disposition_label(d).to_owned(), Tone::Positive),
        (None, Some(d)) => (format!("{}…", disposition_label(d)), Tone::Info),
        (None, None) => ("Needs triage".to_owned(), Tone::Warn),
    };
    let buttons = ACTIONS
        .into_iter()
        .enumerate()
        .map(|(idx, (label, disposition, reason))| {
            let finding_id = id.clone();
            components::secondary_button(SharedString::from(format!("pr-triage-{id}-{idx}")), label)
                .on_click(cx.listener(move |session, _, _, cx| {
                    let reason = reason.map(str::to_owned);
                    session.triage_follow_up(&finding_id, disposition, reason, cx);
                }))
                .into_any_element()
        })
        .collect::<Vec<_>>();
    components::card()
        .flex_none()
        .p(px(16.0))
        .gap(px(12.0))
        .when(confirmed.is_none(), |c| c.border_color(theme::BORDER_AMBER))
        .child(
            row()
                .gap(px(8.0))
                .child(tag(follow_up_kind_label(finding.kind), Tone::Neutral))
                .child(div().flex_1())
                .child(components::tone_pill(status, tone)),
        )
        .child(ctx.body(finding.summary.clone()).text_color(theme::INK))
        .child(
            row()
                .flex_wrap()
                .justify_end()
                .gap(px(8.0))
                .children(buttons),
        )
        .into_any_element()
}

pub(super) fn render_pr_follow_ups(
    ctx: &PrContext<'_>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let findings: Vec<&v1::Finding> = ctx
        .session
        .snapshot
        .findings
        .values()
        .filter(|f| {
            f.kind.is_some()
                && ctx
                    .lane_id
                    .is_none_or(|id| f.lane_id.is_empty() || f.lane_id == id)
        })
        .collect();
    if findings.is_empty() {
        return components::empty_state(
            "circle-check",
            "No follow-ups",
            "Edge cases, missing tests and cleanups found in review show up here.",
        )
        .into_any_element();
    }
    let untriaged = pr_untriaged_count(ctx.session, ctx.lane_id);
    let detail = if untriaged == 0 {
        "All triaged".to_owned()
    } else {
        format!("{untriaged} to triage")
    };
    let mut parts =
        vec![section_bar(ctx, "Follow-ups", Some(ctx.meta(detail)), None).into_any_element()];
    for finding in findings {
        parts.push(render_follow_up(ctx, finding, cx));
    }
    page("pr-follow-ups-scroll", parts)
}
