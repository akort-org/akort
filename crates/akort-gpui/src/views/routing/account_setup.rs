//! The provider shown on Accounts, which is also the one every account action is sent for.

use super::*;

/// Providers the host accepts accounts for, with the names used in the form.
pub(super) const SUPPORTED: [(&str, &str); 5] = [
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("antigravity", "Antigravity"),
    ("opencode", "OpenCode"),
    ("local_v1", "Local endpoint"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AccountTarget {
    /// Key of the provider's registry row.
    pub(super) harness: String,
    /// Key the host takes for its accounts; `None` when accounts cannot be added for it.
    pub(super) provider: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SetupChoice {
    pub(super) harness: String,
    pub(super) provider: &'static str,
    pub(super) label: &'static str,
}

pub(super) fn supported_provider(harness_key: &str) -> Option<&'static str> {
    let key = normalize_account_harness(harness_key);
    SUPPORTED
        .iter()
        .map(|(provider, _)| *provider)
        .find(|provider| *provider == key)
}

fn provider_name(snapshot: &StoreSnapshot, provider: &str) -> String {
    let registered = snapshot
        .harnesses
        .values()
        .find(|h| normalize_account_harness(&h.harness_key) == provider && !h.label.is_empty());
    registered
        .map(|h| h.label.clone())
        .or_else(|| {
            SUPPORTED
                .iter()
                .find(|(key, _)| *key == provider)
                .map(|(_, label)| (*label).to_owned())
        })
        .unwrap_or_else(|| "This provider".to_owned())
}

/// The selected provider, else the first connected one, else the first one an account can be added to.
pub(super) fn resolve_account_target(
    snapshot: &StoreSnapshot,
    selected: &str,
) -> Option<AccountTarget> {
    let known = snapshot.harnesses.contains_key(selected)
        || snapshot
            .accounts
            .values()
            .any(|a| a.harness_key == selected);
    let harness = if known {
        selected.to_owned()
    } else {
        let groups = providers::provider_groups(snapshot);
        groups
            .connected
            .into_iter()
            .chain(
                groups
                    .available
                    .into_iter()
                    .filter(|entry| supported_provider(&entry.key).is_some()),
            )
            .next()?
            .key
    };
    Some(AccountTarget {
        provider: supported_provider(&harness),
        harness,
    })
}

/// Registered providers an account can be added to, connected or not.
pub(super) fn setup_choices(snapshot: &StoreSnapshot) -> Vec<SetupChoice> {
    SUPPORTED
        .iter()
        .filter_map(|(provider, label)| {
            let harness = snapshot.harnesses.values().find(|h| {
                normalize_account_harness(&h.harness_key) == *provider
                    && h.connection != Some(v1::HarnessConnection::Disabled as i32)
            })?;
            Some(SetupChoice {
                harness: harness.harness_key.clone(),
                provider,
                label,
            })
        })
        .collect()
}

/// Checks, at the moment of sending, that the provider the user was shown still takes accounts.
pub(super) fn check_provider(
    snapshot: &StoreSnapshot,
    shown_provider: &str,
) -> Result<&'static str, String> {
    let Some(provider) = supported_provider(shown_provider) else {
        return Err("Accounts for this provider cannot be added from Akort.".to_owned());
    };
    let offered = setup_choices(snapshot)
        .iter()
        .any(|choice| choice.provider == provider)
        || snapshot
            .accounts
            .values()
            .any(|a| normalize_account_harness(&a.harness_key) == provider)
        || snapshot
            .account_sources
            .values()
            .any(|s| s.harness_key == provider);
    if offered {
        Ok(provider)
    } else {
        Err(format!(
            "{} is no longer available on this machine. Pick another provider and try again.",
            provider_name(snapshot, provider)
        ))
    }
}

/// As [`check_provider`], and refuses a sign-in source that belongs to another provider.
pub(super) fn check_login(
    snapshot: &StoreSnapshot,
    source_id: &str,
    shown_provider: &str,
) -> Result<(), String> {
    if shown_provider.is_empty() && !source_id.is_empty() {
        return Ok(());
    }
    let provider = check_provider(snapshot, shown_provider)?;
    match snapshot.account_sources.get(source_id) {
        Some(source) if source.harness_key != provider => Err(format!(
            "That short id already belongs to a {} account. Choose another one.",
            provider_name(snapshot, &source.harness_key)
        )),
        _ => Ok(()),
    }
}

pub(super) fn next_source_priority(snapshot: &StoreSnapshot, provider: &str) -> u32 {
    snapshot
        .account_sources_for_harness(provider)
        .iter()
        .map(|src| src.priority)
        .max()
        .map_or(0, |p| p.saturating_add(1))
}

/// Shows `harness` on Accounts and drops outcomes that belonged to the previous provider.
pub(super) fn select_provider(harness: &str, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let mut st = ui_state().lock();
    st.selected_harness = harness.to_owned();
    st.pools_show_all_pins = false;
    st.force_migrate_target = None;
    let entry = st.add_source_submissions.entry(session_id).or_default();
    if !matches!(entry.state, AddSourceSubmissionState::Pending { .. }) {
        entry.state = AddSourceSubmissionState::Idle;
    }
    cx.notify();
}
