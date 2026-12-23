//! Thread ROI cards and the estimates drawer.

use super::*;

const ROI_NO_DATA: &str = "—";
const ROI_MIN_STRATUM_N: u64 = 10;
pub(super) const ROI_COUNTERFACTUAL_NOTE: &str = "Estimates only. They assume no rework after compaction and stay empty until per-call usage is recorded.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoiCard {
    pub(super) label: &'static str,
    pub(super) value: String,
    pub(super) sub: Vec<String>,
}

fn roi_summary_is_empty(s: &v1::MissionRoiSummary) -> bool {
    s.observed_cost_micros == 0
        && s.coordinator_cost_micros == 0
        && s.routing_savings_micros == 0
        && s.paired_cost_micros == 0
        && s.context_counterfactual_low_micros == 0
        && s.context_counterfactual_mid_micros == 0
        && s.context_counterfactual_high_micros == 0
        && s.compactions_observed == 0
        && s.compactions_avoided_200k == 0
        && s.spec_catches == 0
        && s.spec_spend_micros == 0
        && s.repo_median_fix_round_micros.is_none()
        && s.repo_fix_round_sample_count == 0
        && s.paired_delta_review_savings_pct.is_none()
        && s.file_lock_conflicts_prevented == 0
        && s.stratified_first_pass_approve.is_empty()
}

fn format_pct(part: u64, whole: u64) -> String {
    format!("{:.0}%", part as f64 * 100.0 / whole as f64)
}

fn format_positive_cost_or_dash(micros: i64) -> String {
    u64::try_from(micros)
        .ok()
        .filter(|m| *m > 0)
        .map_or_else(|| ROI_NO_DATA.to_owned(), format_cost_micros)
}

/// Without a caught problem or any spend on specs, nothing was measured, which is not the same as zero.
fn specs_measured(s: &v1::MissionRoiSummary) -> bool {
    s.spec_catches > 0 || s.spec_spend_micros > 0
}

pub(super) fn roi_cards(
    summary: Option<&v1::MissionRoiSummary>,
    usage: &UsageBreakdown,
    partial: bool,
) -> [RoiCard; 4] {
    let summary = summary.filter(|s| !roi_summary_is_empty(s));
    let partial_note = (partial && usage.total() > 0)
        .then(|| format!("{}, still loading", usage_scope_label(UsageScope::Tree)));

    let tokens = {
        let prompt = usage.prompt_total();
        let mut parts = Vec::new();
        if prompt > 0 {
            parts.push(format!("{} cached", format_pct(usage.cache_read, prompt)));
        }
        if let Some(s) = summary {
            parts.push(format!(
                "{} {} observed",
                s.compactions_observed,
                if s.compactions_observed == 1 {
                    "compaction"
                } else {
                    "compactions"
                }
            ));
        }
        RoiCard {
            label: "Tokens",
            value: if usage.total() == 0 {
                ROI_NO_DATA.to_owned()
            } else {
                format!(
                    "{} in · {} out",
                    format_tokens(prompt),
                    format_tokens(usage.output)
                )
            },
            sub: [if parts.is_empty() {
                "No usage recorded yet".to_owned()
            } else {
                parts.join(" · ")
            }]
            .into_iter()
            .chain(partial_note.clone())
            .collect(),
        }
    };

    let spend = match summary.filter(|s| s.observed_cost_micros > 0) {
        Some(s) => {
            let split = if s.coordinator_cost_micros == 0 {
                "Coordinator share not reported".to_owned()
            } else {
                format!(
                    "Coordinator {} ({}), agents {}",
                    format_cost_micros(s.coordinator_cost_micros),
                    format_pct(s.coordinator_cost_micros, s.observed_cost_micros),
                    format_cost_micros(
                        s.observed_cost_micros
                            .saturating_sub(s.coordinator_cost_micros)
                    )
                )
            };
            RoiCard {
                label: "Spend",
                value: format_cost_micros(s.observed_cost_micros),
                sub: [split].into_iter().chain(partial_note).collect(),
            }
        }
        None => RoiCard {
            label: "Spend",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["No priced usage yet".to_owned()],
        },
    };

    let savings = match summary.filter(|s| s.routing_savings_micros != 0) {
        Some(s) => {
            let delta = s.routing_savings_micros.unsigned_abs();
            let root_cost = i128::from(s.paired_cost_micros) + i128::from(s.routing_savings_micros);
            let pct = u64::try_from(root_cost)
                .ok()
                .filter(|r| *r > 0)
                .map(|r| format!(" ({})", format_pct(delta, r)))
                .unwrap_or_default();
            let verb = if s.routing_savings_micros < 0 {
                "more"
            } else {
                "saved"
            };
            RoiCard {
                label: "Saved by routing",
                value: format!("{} {verb}{pct}", format_cost_micros(delta)),
                sub: vec!["Compared with using the main model for everything".to_owned()],
            }
        }
        None => RoiCard {
            label: "Saved by routing",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["Nothing to compare: one model, or no price for the main model".to_owned()],
        },
    };

    let health = match summary {
        Some(s) => {
            let catches = if s.spec_catches == 1 {
                "spec catch"
            } else {
                "spec catches"
            };
            let spend = if s.spec_catches > 0 && s.spec_spend_micros > 0 {
                format!(" ({})", format_cost_micros(s.spec_spend_micros))
            } else {
                String::new()
            };
            let avoided = (s.compactions_avoided_200k > 0).then(|| {
                format!(
                    "{} compactions avoided (estimate)",
                    s.compactions_avoided_200k
                )
            });
            let vs_one_thread = u64::try_from(s.context_counterfactual_mid_micros)
                .ok()
                .filter(|mid| *mid > 0 && s.observed_cost_micros > 0)
                .map(|mid| {
                    format!(
                        "One long thread would cost {} {} (estimate)",
                        format_pct(mid.abs_diff(s.observed_cost_micros), s.observed_cost_micros),
                        if mid >= s.observed_cost_micros {
                            "more"
                        } else {
                            "less"
                        }
                    )
                });
            let fix_round = s.repo_median_fix_round_micros.map(|median| {
                format!(
                    "Median fix-round cost: {} ({} measured)",
                    format_cost_micros(median),
                    s.repo_fix_round_sample_count
                )
            });
            let mut sub: Vec<String> = [avoided, vs_one_thread, fix_round]
                .into_iter()
                .flatten()
                .collect();
            if sub.is_empty() {
                sub.push("No reviews or specs measured yet".to_owned());
            }
            RoiCard {
                label: "Context and specs",
                value: if specs_measured(s) {
                    format!("{} {catches}{spend}", s.spec_catches)
                } else {
                    ROI_NO_DATA.to_owned()
                },
                sub,
            }
        }
        None => RoiCard {
            label: "Context and specs",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["No reviews or specs measured yet".to_owned()],
        },
    };

    [tokens, spend, savings, health]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoiDrawer {
    pub(super) counterfactuals: [(&'static str, String); 3],
    pub(super) guardrails: Vec<(String, String)>,
}

pub(super) fn roi_drawer(summary: Option<&v1::MissionRoiSummary>) -> RoiDrawer {
    let summary = summary.filter(|s| !roi_summary_is_empty(s));
    let cf = |pick: fn(&v1::MissionRoiSummary) -> i64| {
        summary.map_or_else(
            || ROI_NO_DATA.to_owned(),
            |s| format_positive_cost_or_dash(pick(s)),
        )
    };
    let counterfactuals = [
        (
            "Compacting at 200K tokens (low)",
            cf(|s| s.context_counterfactual_low_micros),
        ),
        (
            "Growing to 367K tokens (middle)",
            cf(|s| s.context_counterfactual_mid_micros),
        ),
        (
            "Using a 1M window (high)",
            cf(|s| s.context_counterfactual_high_micros),
        ),
    ];

    let mut guardrails: Vec<(String, String)> = Vec::new();
    match summary {
        None => {
            for label in [
                "Problems caught in specs",
                "Median fix-round cost",
                "Saved by reviewing only changes",
                "File conflicts prevented",
            ] {
                guardrails.push((label.to_owned(), ROI_NO_DATA.to_owned()));
            }
        }
        Some(s) => {
            guardrails.push((
                "Problems caught in specs".to_owned(),
                if specs_measured(s) {
                    format!(
                        "{} · {} spec spend",
                        s.spec_catches,
                        format_cost_micros(s.spec_spend_micros)
                    )
                } else {
                    ROI_NO_DATA.to_owned()
                },
            ));
            guardrails.push((
                "Median fix-round cost".to_owned(),
                s.repo_median_fix_round_micros.map_or_else(
                    || ROI_NO_DATA.to_owned(),
                    |median| {
                        format!(
                            "{} (n={})",
                            format_cost_micros(median),
                            s.repo_fix_round_sample_count
                        )
                    },
                ),
            ));
            guardrails.push((
                "Saved by reviewing only changes".to_owned(),
                s.paired_delta_review_savings_pct
                    .map_or_else(|| ROI_NO_DATA.to_owned(), |p| format!("{p:.1}% (paired)")),
            ));
            guardrails.push((
                "File conflicts prevented".to_owned(),
                s.file_lock_conflicts_prevented.to_string(),
            ));
        }
    }

    let side = |approves: u64, n: u64| {
        if n >= ROI_MIN_STRATUM_N {
            format!("{approves}/{n}")
        } else {
            ROI_NO_DATA.to_owned()
        }
    };
    let strata: Vec<&v1::StratifiedApprovalBucket> = summary
        .map(|s| {
            s.stratified_first_pass_approve
                .iter()
                .filter(|b| {
                    b.planned_sample_count >= ROI_MIN_STRATUM_N
                        || b.adhoc_sample_count >= ROI_MIN_STRATUM_N
                })
                .collect()
        })
        .unwrap_or_default();
    if strata.is_empty() {
        guardrails.push((
            "Approved on first review".to_owned(),
            format!("{ROI_NO_DATA} (needs n ≥ {ROI_MIN_STRATUM_N} per side)"),
        ));
    }
    for b in strata {
        guardrails.push((
            format!("Approved on first review, {} files", b.bucket_key),
            format!(
                "Planned {}, ad-hoc {}",
                side(b.planned_first_pass_approves, b.planned_sample_count),
                side(b.adhoc_first_pass_approves, b.adhoc_sample_count)
            ),
        ));
    }

    RoiDrawer {
        counterfactuals,
        guardrails,
    }
}

#[cfg(test)]
mod tests;
