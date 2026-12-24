//! Footer: approve, land and send, with what is blocking them alongside.

use super::ui::{GUTTER, PrContext, col, row};
use super::*;
use akort_ui_kit::components::Tone;

fn approve_control(ctx: &PrContext<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    let head = ctx.head().to_owned();
    if ctx.pr.is_some_and(is_pr_approved_at_head) {
        return components::tone_pill(PR_APPROVED_BADGE_LABEL, Tone::Positive)
            .id("pr-approved-badge")
            .tooltip(components::text_tooltip(pr_approved_tooltip(&head)))
            .into_any_element();
    }
    let pr_id = ctx
        .pr
        .and_then(|p| p.r#ref.as_ref())
        .map_or_else(|| ctx.pr_id.to_owned(), |r| r.id.clone());
    components::secondary_button("pr-approve", "Approve PR")
        .on_click(cx.listener(move |session, _, _, cx| {
            if pr_id.is_empty() || head.is_empty() {
                session.push_toast(
                    ToastKind::Error,
                    "Cannot approve PR",
                    Some(SharedString::from("Missing PR reference or head SHA")),
                    None,
                    None,
                    None,
                    cx,
                );
            } else {
                session.approve_pr(&pr_id, &head, cx);
            }
        }))
        .into_any_element()
}

pub(super) fn render_action_strip(
    ctx: &PrContext<'_>,
    drawer_open: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let readiness = land_lane_readiness(&ctx.session.snapshot, ctx.pr, ctx.lane_id);
    let blocker = readiness.as_ref().err().cloned();
    let eligible = readiness.is_ok() && ctx.lane_id.is_some();
    let land_primary = !drawer_open && eligible;
    let send_primary = !drawer_open && !land_primary;

    let merge_queue = components::disabled_cta(
        "pr-merge-queue-disabled",
        "Merge queue",
        blocker
            .clone()
            .unwrap_or_else(|| "Merge queue is managed by the repository forge".to_owned()),
    );
    let land = match (readiness, ctx.lane_id) {
        (Ok(head), Some(lane)) => {
            let lane = lane.to_owned();
            let button = if land_primary {
                components::primary_button("pr-land-lane", "Land lane")
            } else {
                components::secondary_button("pr-land-lane", "Land lane")
            };
            button
                .on_click(cx.listener(move |session, _, _, cx| {
                    session.land_lane(&lane, &head, cx);
                }))
                .into_any_element()
        }
        (Err(reason), _) => components::disabled_cta("pr-land-lane-disabled", "Land lane", reason)
            .into_any_element(),
        (Ok(_), None) => components::disabled_cta(
            "pr-land-lane-disabled",
            "Land lane",
            "No lane bound to this PR",
        )
        .into_any_element(),
    };
    let send = match ctx.owner() {
        Some((owner_id, title)) => {
            let label = format!("Send to {title}");
            let button = if send_primary {
                components::primary_button("pr-send-owner", label)
            } else {
                components::secondary_button("pr-send-owner", label)
            };
            button
                .on_click(cx.listener(move |session, _, _, cx| {
                    open_pr_owner_or_toast(session, Some(owner_id.as_str()), cx);
                }))
                .into_any_element()
        }
        None => components::disabled_cta(
            "pr-send-owner-disabled",
            "Send to owner",
            "No live owner assigned to this lane",
        )
        .into_any_element(),
    };
    let (icon, color, hint) = match blocker {
        Some(reason) => ("triangle-alert", Tone::Warn.fg(), reason),
        None => (
            "circle-check",
            Tone::Positive.fg(),
            "Checks and follow-ups are done. Ready to land.".to_owned(),
        ),
    };

    let hint = row()
        .gap(px(6.0))
        .child(components::icon(icon, 13.0, color))
        .child(ctx.meta(hint).min_w_0());
    let (inline_hint, stacked_hint) = if ctx.narrow {
        (None, Some(hint))
    } else {
        (Some(hint.pl(px(4.0))), None)
    };
    col()
        .flex_none()
        .gap(px(10.0))
        .px(px(GUTTER))
        .py(px(12.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .children(stacked_hint)
        .child(
            row()
                .gap(px(8.0))
                .child(approve_control(ctx, cx))
                .child(merge_queue)
                .child(land)
                .children(inline_hint)
                .child(div().flex_1())
                .child(send),
        )
        .into_any_element()
}

pub(super) fn open_pr_owner_or_toast(
    session: &mut DesktopSession,
    owner_agent_id: Option<&str>,
    cx: &mut Context<DesktopSession>,
) {
    let opened = owner_agent_id.is_some_and(|id| session.open_agent_inline_by_id(id, cx));
    if !opened {
        session.push_toast(
            ToastKind::Error,
            "No owning agent available",
            Some(SharedString::from(
                "This PR is not currently bound to a live agent in the thread.",
            )),
            None,
            None,
            None,
            cx,
        );
    }
}
