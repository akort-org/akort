//! The words the Models page uses for roles, models and routes.

use super::*;

/// Roles every workspace has, in the order they are listed.
pub(super) const ROLES: [&str; 12] = [
    "Coordinator",
    "Lead",
    "Implementer",
    "Reviewer",
    "Tester",
    "Watcher",
    "Probe",
    "Research",
    "Architect",
    "Release",
    "Docs",
    "Security",
];

/// Most models a chain names before the rest become "+N".
const MAX_NAMED: usize = 2;
/// A chain up to this long is written out when it fits.
const MAX_WRITTEN_OUT: usize = 3;
/// Average glyph width of the UI font as a share of its size, on the wide side.
const GLYPH_W: f32 = 0.58;

/// The key a role is stored under; a key that is not one of [`ROLES`] is used as given.
pub(super) fn role_key(role: &str) -> String {
    let role = role.trim();
    ROLES
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(role))
        .map_or_else(|| role.to_owned(), str::to_ascii_lowercase)
}

/// "high_reasoning_implementer" reads "High reasoning implementer".
pub fn role_name(role_key: &str) -> String {
    let words = role_key.replace(['_', '-'], " ");
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// `names` in one ordered run that fits `width`, with the ones left out as "+N".
pub(super) fn join_fitting(names: &[String], separator: &str, width: f32, size: f32) -> String {
    let most = if names.len() <= MAX_WRITTEN_OUT {
        names.len()
    } else {
        MAX_NAMED
    };
    for shown in (1..=most).rev() {
        let mut text = names[..shown].join(separator);
        let hidden = names.len() - shown;
        if hidden > 0 {
            text = format!("{text}{separator}+{hidden}");
        }
        if shown == 1 || text.chars().count() as f32 * size * GLYPH_W <= width {
            return text;
        }
    }
    String::new()
}

/// "Claude Opus → GPT-5 → +2": the models of a role in the order they are tried.
pub fn role_chain_text(names: &[String], width: f32) -> String {
    join_fitting(names, " → ", width, theme::size::NODE_TITLE)
}

pub(super) fn harness_label(snapshot: &StoreSnapshot, harness_key: &str) -> String {
    snapshot
        .harnesses
        .get(harness_key)
        .map(|harness| harness.label.trim())
        .filter(|label| !label.is_empty())
        .unwrap_or(harness_key)
        .to_owned()
}

pub(super) fn route_model_label(snapshot: &StoreSnapshot, route: &ChainDraft) -> String {
    if route.model_key.is_empty() {
        return harness_label(snapshot, &route.harness_key);
    }
    snapshot
        .models
        .get(&format!("{}/{}", route.harness_key, route.model_key))
        .map(|model| model.label.trim())
        .filter(|label| !label.is_empty())
        .unwrap_or(&route.model_key)
        .to_owned()
}

/// The name of a model that an approval rule is about; rules do not name a provider.
pub(super) fn rule_model_label(snapshot: &StoreSnapshot, model_key: &str) -> String {
    snapshot
        .models
        .values()
        .find(|model| model.model_key == model_key)
        .map(|model| model.label.trim())
        .filter(|label| !label.is_empty())
        .unwrap_or(model_key)
        .to_owned()
}

/// "Codex, GPT-5".
pub(super) fn route_title(snapshot: &StoreSnapshot, route: &ChainDraft) -> String {
    let provider = harness_label(snapshot, &route.harness_key);
    if route.model_key.is_empty() {
        return provider;
    }
    format!("{provider}, {}", route_model_label(snapshot, route))
}

/// "Codex Atlas. Runs on this machine. 38% used", without the parts nothing is known about.
pub(super) fn route_detail(snapshot: &StoreSnapshot, route: &ChainDraft) -> String {
    let pool = snapshot
        .pools
        .get(&route.pool_key)
        .map(|pool| pool.label.trim())
        .filter(|label| !label.is_empty())
        .unwrap_or(&route.pool_key);
    let place = match route.execution_mode {
        v1::RouteExecutionMode::LocalExecution => "Runs on this machine",
        v1::RouteExecutionMode::RemoteInferenceLocalExecution => {
            "Remote model, runs on this machine"
        }
    };
    let effort = route
        .effort_key
        .as_deref()
        .filter(|effort| !effort.is_empty())
        .map(|effort| format!("{} effort", role_name(effort)));
    let used = least_used_pct(snapshot, &route.harness_key).map(|pct| format!("{pct}% used"));
    [
        Some(pool.to_owned()).filter(|pool| !pool.is_empty()),
        Some(place.to_owned()),
        effort,
        used,
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(". ")
}

/// How far the provider's least used account is.
fn least_used_pct(snapshot: &StoreSnapshot, harness_key: &str) -> Option<u32> {
    snapshot
        .accounts
        .iter()
        .filter(|(_, account)| account.harness_key == harness_key)
        .filter_map(|(id, account)| account_quota_display(snapshot, account, id).0)
        .min_by(f32::total_cmp)
        .map(|used| (used * 100.0).round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_chain_is_one_ordered_run() {
        let text = |models: &[&str], width| role_chain_text(&names(models), width);
        assert_eq!(text(&["Claude Opus"], 400.0), "Claude Opus");
        assert_eq!(
            text(&["Claude Opus", "GPT-5"], 400.0),
            "Claude Opus → GPT-5"
        );
        let four = ["GPT-5", "Claude Opus", "Neon", "Claude Sonnet"];
        assert_eq!(text(&four, 400.0), "GPT-5 → Claude Opus → +2");
        assert_eq!(text(&four, 100.0), "GPT-5 → +3");
        assert_eq!(text(&["Claude Opus", "GPT-5"], 100.0), "Claude Opus → +1");
        assert_eq!(text(&["Claude Opus"], 10.0), "Claude Opus");
        assert_eq!(text(&[], 400.0), "");
    }

    #[test]
    fn a_role_is_stored_lowercase_and_unknown_keys_stay_as_given() {
        assert_eq!(role_key(" Implementer "), "implementer");
        assert_eq!(role_key("Custom_Role"), "Custom_Role");
        assert_eq!(
            role_name("high_reasoning_implementer"),
            "High reasoning implementer"
        );
        assert_eq!(role_name(""), "");
    }
}
