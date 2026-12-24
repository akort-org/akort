//! Checks tab.

use super::actions::open_pr_owner_or_toast;
use super::ui::{PrContext, list_card, page, refresh_button, row, section_bar};
use super::*;
use akort_ui_kit::components::Tone;

fn check_status(status: Option<i32>) -> (&'static str, &'static str, Tone) {
    match status.and_then(|raw| v1::CheckStatus::try_from(raw).ok()) {
        Some(v1::CheckStatus::Success) => ("circle-check", "Passed", Tone::Positive),
        Some(v1::CheckStatus::Failure) => ("circle-x", "Failed", Tone::Danger),
        Some(v1::CheckStatus::Running) => ("loader", "Running", Tone::Info),
        Some(v1::CheckStatus::Pending) | None => ("clock", "Pending", Tone::Neutral),
        Some(v1::CheckStatus::Skipped) => ("ban", "Skipped", Tone::Neutral),
        Some(v1::CheckStatus::Cancelled) => ("ban", "Cancelled", Tone::Neutral),
    }
}

fn check_name(check: &v1::PrCheck) -> String {
    if !check.name.is_empty() {
        return check.name.clone();
    }
    check
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "Unnamed check".to_owned())
}

fn send_control(
    owner: Option<(String, String)>,
    idx: usize,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match owner {
        Some((agent_id, label)) => {
            components::secondary_button(("pr-check-send", idx), format!("Send to {label}"))
                .flex_none()
                .on_click(cx.listener(move |session, _, _, cx| {
                    open_pr_owner_or_toast(session, Some(agent_id.as_str()), cx);
                }))
                .into_any_element()
        }
        None => components::disabled_cta(
            ("pr-check-send-disabled", idx),
            "Send to owner",
            "No live owner assigned to this lane",
        )
        .into_any_element(),
    }
}

pub(super) fn render_checks(
    ctx: &PrContext<'_>,
    checks: &[&v1::PrCheck],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let refresh = refresh_button(
        ctx,
        "pr-checks-refresh",
        PrCollectionKind::Checks,
        pr_checks_fingerprint,
        cx,
    );
    if checks.is_empty() {
        let loading = ctx.is_loading(PrCollectionKind::Checks, ctx.pr_id, cx);
        let (title, body) = match (ctx.pr, loading) {
            (None, _) => ("No PR selected", "Select a PR to see its checks."),
            (_, true) => ("Loading checks…", "This only takes a moment."),
            _ => (
                "No checks yet",
                "Checks show up here once CI reports on this PR.",
            ),
        };
        return components::empty_state("list-checks", title, body)
            .child(refresh)
            .into_any_element();
    }

    let summary = summarize_pr_checks(checks);
    let mut detail = format!("{} of {} passed", summary.passed, summary.total);
    for (count, label) in [
        (summary.failed, "failed"),
        (summary.running, "running"),
        (summary.pending, "pending"),
    ] {
        if count > 0 {
            detail.push_str(&format!(" · {count} {label}"));
        }
    }

    let owner = ctx.owner();
    let rows: Vec<AnyElement> = checks
        .iter()
        .enumerate()
        .map(|(idx, check)| {
            let (icon, label, tone) = check_status(check.status);
            let failed = tone == Tone::Danger;
            let short_sha: String = check.head_sha.chars().take(7).collect();
            let mut line = row()
                .id(("pr-check-row", idx))
                .min_h(px(44.0))
                .px(px(16.0))
                .py(px(6.0))
                .gap(px(12.0))
                .child(components::icon(icon, 14.0, tone.fg()))
                .child(ctx.code(check_name(check)).flex_1().min_w_0().truncate())
                .children((!short_sha.is_empty()).then(|| ctx.code_meta(short_sha).flex_none()));
            line = if failed {
                line.child(components::tone_pill(label, tone))
                    .child(send_control(owner.clone(), idx, cx))
            } else {
                line.child(ctx.meta(label).flex_none())
            };
            line.into_any_element()
        })
        .collect();
    page(
        "pr-checks-scroll",
        vec![
            section_bar(ctx, "Checks", Some(ctx.meta(detail)), Some(refresh)).into_any_element(),
            list_card(rows).into_any_element(),
        ],
    )
}
