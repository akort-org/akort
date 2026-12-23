//! How the Usage numbers are calculated: comparisons, reviews, spec decisions and file locks.

use super::*;
use crate::views::settings::parts::disclosure_row;

/// A label beside a value that may be a sentence, so both wrap.
fn fact_row(label: String, value: String, bump: f32) -> AnyElement {
    row()
        .items_start()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(
            components::text(theme::size::CHROME + bump, theme::MUTED, label)
                .flex_1()
                .min_w_0(),
        )
        .child(
            components::text(theme::size::CHROME + bump, theme::BODY, value)
                .flex_1()
                .min_w_0(),
        )
        .into_any_element()
}

fn facts(rows: impl IntoIterator<Item = (String, String)>, bump: f32) -> Div {
    divided(
        rows.into_iter()
            .map(|(label, value)| fact_row(label, value, bump)),
    )
}

fn heading(title: &'static str, note: Option<&'static str>, bump: f32) -> Div {
    title_block(title, note.map(Into::into), bump)
        .flex_none()
        .px(px(16.0))
        .pt(px(14.0))
        .pb(px(4.0))
}

fn calculation_card(
    bump: f32,
    cx: &mut Context<DesktopSession>,
    body: impl FnOnce(&mut Context<DesktopSession>) -> Div,
) -> Div {
    components::card().child(disclosure_row(
        "usage-calculation",
        "How these numbers are calculated",
        Some("Comparisons, reviews, spec decisions and file locks.".into()),
        "",
        bump,
        cx,
        |cx| body(cx).debug_selector(|| "usage-calculation-body".to_owned()),
    ))
}

pub(super) fn render_methodology(
    drawer: RoiDrawer,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    calculation_card(bump, cx, move |_| {
        let estimates = drawer
            .counterfactuals
            .into_iter()
            .map(|(label, value)| (label.to_owned(), value));
        col()
            .child(heading(
                "The same work in one long thread",
                Some(ROI_COUNTERFACTUAL_NOTE),
                bump,
            ))
            .child(facts(estimates, bump))
            .child(components::hairline_h())
            .child(heading("Planning and review", None, bump))
            .child(facts(drawer.guardrails, bump))
    })
}

fn efficiency_facts(eff: &DelegationEfficiency) -> Vec<(&'static str, String)> {
    let empty = eff.actual_total_tokens == 0
        && eff.planned_lane_count == 0
        && eff.adhoc_lane_count == 0
        && eff.resolved_spec_decisions == 0
        && eff.open_spec_decisions == 0;
    if empty {
        return Vec::new();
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
    rows
}

pub(super) fn render_efficiency(
    eff: &DelegationEfficiency,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let rows = efficiency_facts(eff);
    let loading = (!eff.usage_pages_complete).then_some("Still loading older usage.");
    calculation_card(bump, cx, move |_| {
        if rows.is_empty() {
            return col().child(components::empty_state(
                "activity",
                "Nothing measured yet",
                "Numbers appear as agents finish turns and reviews.",
            ));
        }
        let rows = rows
            .into_iter()
            .map(|(label, value)| (label.to_owned(), value));
        col()
            .child(heading("Delegation and planning", loading, bump))
            .child(facts(rows, bump))
    })
}
