//! Usage numbers: formatting, scoping and the four tiles of non-thread scopes.

use super::*;

pub(super) fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 100_000 {
        format!("{}K", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub(super) fn format_cost_micros(micros: u64) -> String {
    format!("${:.2}", micros as f64 / 1_000_000.0)
}

fn format_optional_cost_micros(has_cost_data: bool, micros: u64) -> String {
    if has_cost_data {
        format_cost_micros(micros)
    } else {
        "—".to_owned()
    }
}

fn format_tenths(tenths: u16) -> String {
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn partial_pricing_label(eff: &DelegationEfficiency) -> Option<String> {
    (!eff.all_samples_priced && eff.total_sample_count > 0).then(|| {
        format!(
            "Partial pricing ({}/{} samples)",
            eff.priced_sample_count, eff.total_sample_count
        )
    })
}

fn format_spend_metric(eff: &DelegationEfficiency, scope_sub: &str) -> (String, String) {
    if let Some(partial) = partial_pricing_label(eff) {
        return ("—".to_owned(), partial);
    }
    (
        format_optional_cost_micros(eff.has_cost_data, eff.actual_cost_micros),
        scope_sub.to_owned(),
    )
}

fn format_savings_metric(eff: &DelegationEfficiency) -> (String, String) {
    if let Some(partial) = partial_pricing_label(eff) {
        return ("—".to_owned(), partial);
    }
    let cost_saved_micros = eff
        .estimated_single_thread_cost_micros
        .saturating_sub(eff.actual_cost_micros);
    let value = if eff.has_cost_data && eff.all_samples_priced && cost_saved_micros > 0 {
        format!("~{} saved", format_cost_micros(cost_saved_micros))
    } else {
        "—".to_owned()
    };
    let sub = if eff.input_token_savings_pct > 0 {
        format!("~{}% fewer input (est.)", eff.input_token_savings_pct)
    } else {
        "Counterfactual baseline".to_owned()
    };
    (value, sub)
}

pub(super) fn format_efficiency_recorded_cost(eff: &DelegationEfficiency) -> String {
    if let Some(partial) = partial_pricing_label(eff) {
        partial
    } else {
        format_optional_cost_micros(eff.has_cost_data, eff.actual_cost_micros)
    }
}

pub(super) fn format_efficiency_estimated_cost(eff: &DelegationEfficiency) -> String {
    if eff.has_cost_data && eff.all_samples_priced {
        format!(
            "~{}",
            format_cost_micros(eff.estimated_single_thread_cost_micros)
        )
    } else {
        "—".to_owned()
    }
}

pub(super) fn format_spec_decisions_summary(resolved: usize, open: usize) -> String {
    format!("{resolved} resolved · {open} open")
}

pub(super) fn format_verified_lanes_and_locks(verified: usize, collisions: usize) -> String {
    format!(
        "{verified} passing lane {} · {collisions} file-lock {}",
        if verified == 1 { "gate" } else { "gates" },
        if collisions == 1 {
            "collision"
        } else {
            "collisions"
        },
    )
}

pub(super) fn format_first_pass_approval(
    prefix: &str,
    first_pass_count: usize,
    reviewed_count: usize,
    first_pass_pct: u8,
    avg_rounds_tenths: u16,
) -> String {
    if reviewed_count == 0 {
        return format!("{prefix}: No reviews yet");
    }
    format!(
        "{prefix}: {first_pass_count}/{reviewed_count} ({first_pass_pct}%) · {} avg rounds",
        format_tenths(avg_rounds_tenths),
    )
}

pub(super) const fn usage_scope_label(scope: UsageScope) -> &'static str {
    match scope {
        UsageScope::Thread => "This agent",
        UsageScope::Tree => "This thread",
        UsageScope::Account => "This account",
        UsageScope::Provider => "This provider",
    }
}

pub(super) fn resolve_selected_account_key(
    snapshot: &StoreSnapshot,
    selected_harness: &str,
    selected_account: Option<&str>,
) -> Option<String> {
    if let Some(id) = selected_account
        && let Some(acct) = snapshot.accounts.get(id)
        && (selected_harness.is_empty() || acct.harness_key == selected_harness)
    {
        return Some(id.to_owned());
    }
    let mut matching: Vec<(&String, &v1::Account)> = snapshot
        .accounts
        .iter()
        .filter(|(_, a)| selected_harness.is_empty() || a.harness_key == selected_harness)
        .collect();
    matching.sort_by(|(_, a), (_, b)| {
        let rank = |label: &str| match label {
            "North" => 0,
            "Team" => 1,
            "Studio" => 2,
            _ => 3,
        };
        rank(&a.label)
            .cmp(&rank(&b.label))
            .then_with(|| a.label.cmp(&b.label))
    });
    matching.first().map(|(id, _)| (*id).clone())
}

pub(super) fn scoped_delegation_efficiency(
    snapshot: &StoreSnapshot,
    scope: UsageScope,
    active_agent_id: Option<&str>,
    selected_account_key: Option<&str>,
    selected_harness: &str,
) -> DelegationEfficiency {
    match scope {
        UsageScope::Thread => match active_agent_id.filter(|id| !id.is_empty()) {
            Some(agent_id) => {
                snapshot.delegation_efficiency_scoped(None, Some(agent_id), None, None)
            }
            None => DelegationEfficiency::default(),
        },
        // The Tree page renders the ROI cards instead, so it never pays for the usage scan.
        UsageScope::Tree => DelegationEfficiency::default(),
        UsageScope::Account => match selected_account_key {
            Some(account_key) => {
                snapshot.delegation_efficiency_scoped(None, None, Some(account_key), None)
            }
            None => DelegationEfficiency::default(),
        },
        UsageScope::Provider if selected_harness.is_empty() => DelegationEfficiency::default(),
        UsageScope::Provider => {
            snapshot.delegation_efficiency_scoped(None, None, None, Some(selected_harness))
        }
    }
}

pub(super) fn scoped_usage_metrics(eff: &DelegationEfficiency, scope_sub: &str) -> [RoiCard; 4] {
    let total_tokens = eff.actual_total_tokens;
    let cached_pct = if total_tokens > 0 {
        (eff.actual_cached_tokens as f32 / total_tokens as f32).clamp(0.0, 1.0) * 100.0
    } else {
        0.0
    }
    .round() as u32;
    let (spend_val, spend_sub) = format_spend_metric(eff, scope_sub);
    let (savings_val, savings_sub) = format_savings_metric(eff);
    [
        RoiCard {
            label: "Tokens",
            value: if total_tokens > 0 {
                format!("{} total", format_tokens(total_tokens))
            } else {
                "0 total".to_owned()
            },
            sub: vec![format!(
                "{} {}",
                eff.active_agent_count,
                if eff.active_agent_count == 1 {
                    "agent"
                } else {
                    "agents"
                }
            )],
        },
        RoiCard {
            label: "Prompt cache",
            value: if total_tokens > 0 {
                format!("{cached_pct}% cached")
            } else {
                "—".to_owned()
            },
            sub: vec![format_tokens(eff.actual_cached_tokens)],
        },
        RoiCard {
            label: "Spend",
            value: spend_val,
            sub: vec![spend_sub],
        },
        RoiCard {
            label: "Saved by delegating (estimate)",
            value: savings_val,
            sub: vec![savings_sub],
        },
    ]
}

#[cfg(test)]
mod tests;
