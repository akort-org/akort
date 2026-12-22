//! Which provider Accounts shows, and the provider an open account form is bound to.

use akort_proto::ACCOUNT_PROVIDERS;

use super::*;

/// The provider an account action is for, fixed when the user chose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProviderBinding {
    /// Key the host takes for its accounts.
    pub(super) provider: &'static str,
    /// Whether the registry listed it at that moment; the host also takes accounts without a row.
    registered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AccountTarget {
    pub(super) harness: String,
    /// `None` when accounts cannot be added for it.
    pub(super) binding: Option<ProviderBinding>,
}

fn registry_row<'a>(snapshot: &'a StoreSnapshot, provider: &str) -> Option<&'a v1::Harness> {
    snapshot
        .harnesses
        .values()
        .find(|h| normalize_account_harness(&h.harness_key) == provider)
}

fn turned_off(harness: &v1::Harness) -> bool {
    harness.connection == Some(v1::HarnessConnection::Disabled as i32)
}

pub(super) fn supported_provider(harness_key: &str) -> Option<&'static str> {
    let key = normalize_account_harness(harness_key);
    ACCOUNT_PROVIDERS
        .into_iter()
        .find(|provider| *provider == key)
}

/// Name of a supported provider the registry has no label for.
pub(super) fn provider_title(harness_key: &str) -> Option<&'static str> {
    Some(match supported_provider(harness_key)? {
        "claude" => "Claude",
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        "opencode" => "OpenCode",
        "local_v1" => "Local endpoint",
        other => other,
    })
}

impl ProviderBinding {
    pub(super) fn new(snapshot: &StoreSnapshot, harness_key: &str) -> Option<Self> {
        let provider = supported_provider(harness_key)?;
        Some(Self {
            provider,
            registered: registry_row(snapshot, provider).is_some(),
        })
    }

    pub(super) fn target(self, snapshot: &StoreSnapshot) -> AccountTarget {
        AccountTarget {
            harness: registry_row(snapshot, self.provider)
                .map_or_else(|| self.provider.to_owned(), |h| h.harness_key.clone()),
            binding: Some(self),
        }
    }

    /// Why nothing can be sent for this provider right now.
    pub(super) fn refusal(self, snapshot: &StoreSnapshot) -> Option<String> {
        let label = || providers::provider_label(snapshot, self.provider);
        match registry_row(snapshot, self.provider) {
            Some(row) if turned_off(row) => {
                Some(format!("{} is turned off on this machine.", label()))
            }
            None if self.registered => Some(format!(
                "{} is no longer available on this machine. Pick another provider, or try again when it is back.",
                label()
            )),
            _ => None,
        }
    }
}

/// The selected provider, else the first one in use, else the first registered one that takes accounts.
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
        binding: ProviderBinding::new(snapshot, &harness),
        harness,
    })
}

/// What Accounts shows: the open form's own provider, whatever the snapshot says since.
pub(super) fn page_target(snapshot: &StoreSnapshot, session_id: EntityId) -> Option<AccountTarget> {
    let st = ui_state().lock();
    match st
        .add_source_forms
        .get(&session_id)
        .and_then(AddSourceForm::open_binding)
    {
        Some(binding) => Some(binding.target(snapshot)),
        None => resolve_account_target(snapshot, &st.selected_harness),
    }
}

/// Registered providers that take accounts; with none, every one the host supports without a row.
pub(super) fn setup_choices(snapshot: &StoreSnapshot) -> Vec<ProviderBinding> {
    let registered: Vec<ProviderBinding> = ACCOUNT_PROVIDERS
        .into_iter()
        .filter(|provider| registry_row(snapshot, provider).is_some_and(|row| !turned_off(row)))
        .filter_map(|provider| ProviderBinding::new(snapshot, provider))
        .collect();
    if !registered.is_empty() {
        return registered;
    }
    ACCOUNT_PROVIDERS
        .into_iter()
        .filter(|provider| registry_row(snapshot, provider).is_none())
        .filter_map(|provider| ProviderBinding::new(snapshot, provider))
        .collect()
}

/// Refuses a provider the host takes no accounts for, or a source that belongs to another one.
pub(super) fn check_login(
    snapshot: &StoreSnapshot,
    source_id: &str,
    provider_key: &str,
) -> Result<(), String> {
    if provider_key.is_empty() && !source_id.is_empty() {
        return Ok(());
    }
    let Some(provider) = supported_provider(provider_key) else {
        return Err("Accounts for this provider cannot be added from Akort.".to_owned());
    };
    match snapshot.account_sources.get(source_id) {
        Some(source) if source.harness_key != provider => Err(format!(
            "That short id already belongs to a {} account. Choose another one.",
            providers::provider_label(snapshot, &source.harness_key)
        )),
        _ => Ok(()),
    }
}

/// CLI sign-in for the provider the user was shown.
pub(super) fn sign_in(
    session: &mut DesktopSession,
    binding: ProviderBinding,
    source_id: &str,
    login_profile: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    if let Some(message) = binding.refusal(&session.snapshot) {
        let label = providers::provider_label(&session.snapshot, binding.provider);
        fail_local_login(label, message, cx);
        return;
    }
    trigger_local_account_login(
        session,
        source_id,
        binding.provider,
        login_profile,
        None,
        cx,
    );
}

pub(super) fn next_source_priority(snapshot: &StoreSnapshot, provider: &str) -> u32 {
    snapshot
        .account_sources_for_harness(provider)
        .iter()
        .map(|src| src.priority)
        .max()
        .map_or(0, |p| p.saturating_add(1))
}

/// Shows `harness` on Accounts; a form bound to another provider closes and keeps its draft.
pub(super) fn select_provider(harness: &str, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let mut st = ui_state().lock();
    st.selected_harness = harness.to_owned();
    st.pools_show_all_pins = false;
    st.force_migrate_target = None;
    if let Some(form) = st.add_source_forms.get_mut(&session_id)
        && form.open_binding().map(|bound| bound.provider) != supported_provider(harness)
    {
        form.close();
    }
    drop(st);
    cx.notify();
}
