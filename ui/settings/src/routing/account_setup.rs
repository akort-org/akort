//! Which providers take accounts, and the provider an account form is bound to.

use std::sync::Arc;

use super::*;
use crate::settings::page::first_time;
use akort_ui_kit::components::Tone;
use akort_ui_session::providers::{
    ListingNotice, account_providers, descriptor, dropped_notice, held_providers, held_reason,
    listing_notice, takes_accounts,
};

/// The provider an account action is for, fixed when the user chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderBinding {
    /// Key the host takes for its accounts.
    pub(super) provider: Arc<str>,
    /// Whether the registry listed it at that moment; the host also takes accounts without a row.
    registered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AccountTarget {
    pub(super) harness: String,
    /// `None` when accounts cannot be added for it.
    pub(super) binding: Option<ProviderBinding>,
}

/// The host's descriptor of a provider that takes accounts, or why none can be added for `key`.
pub(super) fn account_provider<'a>(
    snapshot: &'a StoreSnapshot,
    key: &str,
) -> Result<&'a v1::ProviderDescriptor, String> {
    if let Some(notice) = listing_notice(&snapshot.provider_listing) {
        return Err(notice.text().to_owned());
    }
    let provider = descriptor(snapshot, key);
    if let Some(reason) = provider.and_then(held_reason) {
        return Err(reason.to_owned());
    }
    provider
        .filter(|provider| takes_accounts(provider))
        .ok_or_else(|| "Accounts for this provider cannot be added from Akort.".to_owned())
}

fn registry_row<'a>(snapshot: &'a StoreSnapshot, provider: &str) -> Option<&'a v1::Harness> {
    let harness = descriptor(snapshot, provider).map(|provider| provider.harness_key.as_str());
    snapshot.harnesses.values().find(|h| {
        providers::same_provider(&h.harness_key, provider)
            || harness == Some(h.harness_key.as_str())
    })
}

fn turned_off(harness: &v1::Harness) -> bool {
    harness.connection == Some(v1::HarnessConnection::Disabled as i32)
}

impl AccountTarget {
    pub(super) fn of(snapshot: &StoreSnapshot, harness_key: &str) -> Self {
        Self {
            harness: harness_key.to_owned(),
            binding: ProviderBinding::new(snapshot, harness_key),
        }
    }
}

impl ProviderBinding {
    pub(super) fn new(snapshot: &StoreSnapshot, harness_key: &str) -> Option<Self> {
        let provider = account_provider(snapshot, harness_key).ok()?;
        Some(Self::to(snapshot, provider))
    }

    fn to(snapshot: &StoreSnapshot, provider: &v1::ProviderDescriptor) -> Self {
        Self {
            provider: provider.provider_key.as_str().into(),
            registered: registry_row(snapshot, &provider.provider_key).is_some(),
        }
    }

    /// Why nothing can be sent for this provider right now.
    pub(super) fn refusal(&self, snapshot: &StoreSnapshot) -> Option<String> {
        if let Err(reason) = account_provider(snapshot, &self.provider) {
            return Some(reason);
        }
        let label = || providers::provider_label(snapshot, &self.provider);
        match registry_row(snapshot, &self.provider) {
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

/// The providers that take accounts and are not turned off, in the host's order.
pub(super) fn setup_choices(snapshot: &StoreSnapshot) -> Vec<ProviderBinding> {
    account_providers(snapshot)
        .filter(|provider| !registry_row(snapshot, &provider.provider_key).is_some_and(turned_off))
        .map(|provider| ProviderBinding::to(snapshot, provider))
        .collect()
}

/// The providers this machine cannot use, unless they are turned off anyway.
pub(super) fn held_choices(
    snapshot: &StoreSnapshot,
) -> impl Iterator<Item = &v1::ProviderDescriptor> {
    held_providers(snapshot)
        .filter(|provider| !registry_row(snapshot, &provider.provider_key).is_some_and(turned_off))
}

/// Why no provider can be offered, or how many the host lists that could not be read.
pub(super) fn listing_text(snapshot: &StoreSnapshot) -> Option<(Tone, String)> {
    let listing = &snapshot.provider_listing;
    match listing_notice(listing) {
        Some(ListingNotice::Loading) => Some((Tone::Info, ListingNotice::Loading.text().into())),
        Some(notice) => Some((Tone::Warn, notice.text().to_owned())),
        None => dropped_notice(listing).map(|text| (Tone::Warn, text)),
    }
}

pub(super) fn render_listing_notice(snapshot: &StoreSnapshot, bump: f32) -> Option<Div> {
    let (tone, text) = listing_text(snapshot)?;
    let selector = format!("provider-listing:{text}");
    Some(notice(tone, text, bump).debug_selector(move || selector))
}

/// Reads the list again once per visit while it is not loaded or says a sign-in is blocked.
pub(super) fn ensure_listing(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let listing = &session.snapshot.provider_listing;
    let mut providers = listing.providers().iter();
    let settled = listing_notice(listing) != Some(ListingNotice::Loading)
        && providers.all(|provider| provider.login_blocker.is_empty());
    let seq = session.settings_visit_seq();
    if settled || !first_time(session.entity_id, seq, "provider-listing", cx) {
        return;
    }
    let this = cx.weak_entity();
    cx.defer(move |cx| {
        this.update(cx, |session, cx| session.refresh_account_sources(cx))
            .ok();
    });
}

/// The provider of the account or sign-in source `id`.
pub(super) fn provider_of<'a>(snapshot: &'a StoreSnapshot, id: &str) -> Option<&'a str> {
    let source = snapshot.account_sources.get(id);
    let account = snapshot.accounts.get(id);
    source
        .map(|source| source.harness_key.as_str())
        .or_else(|| account.map(|account| account.harness_key.as_str()))
        .filter(|provider| !provider.is_empty())
}

/// Refuses a provider the host takes no accounts for, or a source that belongs to another one.
pub(super) fn check_login(
    snapshot: &StoreSnapshot,
    source_id: &str,
    provider_key: &str,
) -> Result<(), String> {
    let provider = &account_provider(snapshot, provider_key)?.provider_key;
    match snapshot.account_sources.get(source_id) {
        Some(source) if !providers::same_provider(&source.harness_key, provider) => Err(format!(
            "That short id already belongs to a {} account. Choose another one.",
            providers::provider_label(snapshot, &source.harness_key)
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

/// Records the provider on screen; what was open for another one closes.
pub(super) fn show_provider(harness: &str) {
    let mut st = ui_state().lock();
    if st.selected_harness != harness {
        st.selected_harness = harness.to_owned();
        st.pools_show_all_pins = false;
        st.force_migrate_target = None;
        st.expanded_account_actions = None;
    }
}
