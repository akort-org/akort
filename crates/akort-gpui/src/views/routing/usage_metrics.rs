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
    if !eff.has_cost_data {
        return ("—".to_owned(), "No priced usage yet".to_owned());
    }
    (
        format_cost_micros(eff.actual_cost_micros),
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
        format!("~{}% fewer input tokens", eff.input_token_savings_pct)
    } else {
        "Nothing to compare yet".to_owned()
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

/// Usage of one agent, account or provider; an empty key measures nothing, never everything.
pub(super) fn scoped_delegation_efficiency(
    snapshot: &StoreSnapshot,
    scope: UsageScope,
    key: &str,
) -> DelegationEfficiency {
    if key.is_empty() {
        return DelegationEfficiency::default();
    }
    match scope {
        UsageScope::Thread => snapshot.delegation_efficiency_scoped(None, Some(key), None, None),
        UsageScope::Account => snapshot.delegation_efficiency_scoped(None, None, Some(key), None),
        UsageScope::Provider => snapshot.delegation_efficiency_scoped(None, None, None, Some(key)),
        // The Tree page renders the ROI cards instead, so it never pays for the usage scan.
        UsageScope::Tree => DelegationEfficiency::default(),
    }
}

/// What a tile says while it has no number: nothing was used, or older pages are still on their way.
fn no_usage_note(eff: &DelegationEfficiency) -> String {
    if eff.usage_pages_complete {
        "No usage recorded yet".to_owned()
    } else {
        "Still loading usage".to_owned()
    }
}

pub(super) fn scoped_usage_metrics(eff: &DelegationEfficiency, scope_sub: &str) -> [RoiCard; 4] {
    let total = eff.actual_total_tokens;
    let (spend, spend_sub) = format_spend_metric(eff, scope_sub);
    let (saved, saved_sub) = format_savings_metric(eff);
    let (tokens, tokens_sub, cached, cached_sub) = if total == 0 {
        let note = no_usage_note(eff);
        ("—".to_owned(), note.clone(), "—".to_owned(), note)
    } else {
        let share = (eff.actual_cached_tokens as f64 * 100.0 / total as f64).round();
        let noun = if eff.active_agent_count == 1 {
            "agent"
        } else {
            "agents"
        };
        (
            format!("{} total", format_tokens(total)),
            format!("{} {noun}", eff.active_agent_count),
            format!("{share}% cached"),
            format!("{} tokens", format_tokens(eff.actual_cached_tokens)),
        )
    };
    [
        ("Tokens", tokens, tokens_sub),
        ("Prompt cache", cached, cached_sub),
        ("Spend", spend, spend_sub),
        ("Saved by delegating (estimate)", saved, saved_sub),
    ]
    .map(|(label, value, sub)| RoiCard {
        label,
        value,
        sub: vec![sub],
    })
}

#[cfg(test)]
mod tests;
