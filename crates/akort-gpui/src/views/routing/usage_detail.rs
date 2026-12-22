//! Secondary usage detail: estimates, planning efficiency and how they are computed.

use super::*;
use crate::views::settings::widgets::{disclosure, value_row};

pub(super) fn render_methodology(
    drawer: RoiDrawer,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let list = |rows: Vec<(String, String)>| {
        divided(
            rows.into_iter()
                .map(|(label, value)| value_row(label, value, bump).into_any_element()),
        )
        .bg(theme::NAV)
        .rounded(px(theme::radius::INPUT))
    };
    components::card().child(disclosure(
        "usage-roi-drawer-toggle",
        "How these numbers are calculated",
        bump,
        cx,
        move |_| {
            let estimates = drawer
                .counterfactuals
                .into_iter()
                .map(|(label, value)| (label.to_owned(), value))
                .collect();
            col()
                .child(title_block(
                    "The same work in one long thread",
                    Some(ROI_COUNTERFACTUAL_NOTE.into()),
                    bump,
                ))
                .child(list(estimates))
                .child(components::title(
                    theme::size::NODE_TITLE + bump,
                    "Planning and review",
                ))
                .child(list(drawer.guardrails))
        },
    ))
}

pub(super) fn render_efficiency_card(eff: &DelegationEfficiency, bump: f32) -> gpui::Stateful<Div> {
    let empty = eff.actual_total_tokens == 0
        && eff.planned_lane_count == 0
        && eff.adhoc_lane_count == 0
        && eff.resolved_spec_decisions == 0
        && eff.open_spec_decisions == 0;
    let card = components::card().id("usage-delegation-efficiency-card");
    if empty {
        return card.child(components::empty_state(
            "activity",
            "Nothing measured yet",
            "Numbers appear as agents finish turns and reviews.",
        ));
    }
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    if eff.actual_total_tokens > 0 {
        rows.push((
            "Recorded",
            format!(
                "{} tokens, {}",
                format_tokens(eff.actual_total_tokens),
                format_efficiency_recorded_cost(eff)
            ),
        ));
        rows.push((
            "Same work in one thread (estimate)",
            format!(
                "~{} tokens, {}",
                format_tokens(eff.estimated_single_thread_tokens),
                format_efficiency_estimated_cost(eff)
            ),
        ));
        rows.push((
            "Input tokens avoided (estimate)",
            format!("~{}%", eff.input_token_savings_pct),
        ));
    }
    rows.push((
        "Approved on first review",
        format!(
            "{}. {}",
            format_first_pass_approval(
                "Planned",
                eff.planned_first_pass_count,
                eff.planned_reviewed_count,
                eff.planned_first_pass_pct,
                eff.planned_avg_rounds_tenths,
            ),
            format_first_pass_approval(
                "Ad-hoc",
                eff.adhoc_first_pass_count,
                eff.adhoc_reviewed_count,
                eff.adhoc_first_pass_pct,
                eff.adhoc_avg_rounds_tenths,
            )
        ),
    ));
    rows.push((
        "Spec decisions",
        format_spec_decisions_summary(eff.resolved_spec_decisions, eff.open_spec_decisions),
    ));
    rows.push((
        "Verified lanes and file locks",
        format_verified_lanes_and_locks(eff.delta_review_saves, eff.file_lock_collisions),
    ));
    let note = (!eff.usage_pages_complete).then(|| "Still loading older usage".into());
    card.child(card_header("Delegation and planning", note, bump))
        .child(divided(rows.into_iter().map(|(label, value)| {
            value_row(label, value, bump).into_any_element()
        })))
}
