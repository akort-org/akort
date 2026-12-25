//! How a provider looks and reads in Step 01, from what the host says about it.

use std::sync::Arc;

use akort_client::{StoreSnapshot, account_provider, v1};
use akort_ui_kit::theme::Token;
use akort_ui_session::providers::{account_title, descriptor, hooks, provider_title};

/// Fill, edge and text of the two-letter mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mark {
    pub(super) letters: String,
    pub(super) fill: Token,
    pub(super) edge: Token,
    pub(super) text: Token,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderView {
    pub(super) key: Arc<str>,
    pub(super) label: String,
    /// What an account of it is called.
    pub(super) account_label: String,
    /// What a person pays for to use it; empty when the host does not say.
    pub(super) subscription: String,
    pub(super) terminal_command: String,
    pub(super) mark: Mark,
    pub(super) hooks: v1::ProviderHooks,
    /// Why its sign-in cannot run on the host.
    pub(super) login_blocker: Option<String>,
    /// Its place in the host's list; one the host does not list comes after all others.
    pub(super) order: usize,
}

fn given(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl ProviderView {
    /// A provider the host does not describe gets a neutral look and its raw key as its name.
    pub(super) fn of(snapshot: &StoreSnapshot, key: &str) -> Arc<Self> {
        let listed = descriptor(snapshot, key);
        let key = listed.map_or(key.trim(), |provider| provider.provider_key.as_str());
        let mut providers = snapshot.provider_listing.providers().iter();
        let place = listed.and_then(|own| providers.position(|other| std::ptr::eq(other, own)));
        let badge = listed.and_then(|provider| provider.badge.as_ref());
        Arc::new(Self {
            key: account_provider(key).into(),
            label: provider_title(snapshot, key),
            account_label: account_title(snapshot, key),
            subscription: listed.map_or_else(String::new, |p| p.subscription.trim().to_owned()),
            terminal_command: listed
                .map_or_else(String::new, |p| p.terminal_command.trim().to_owned()),
            mark: badge.map_or_else(Mark::neutral, Mark::of),
            hooks: listed.map(hooks).unwrap_or_default(),
            login_blocker: listed.and_then(|provider| given(&provider.login_blocker)),
            order: place.unwrap_or(usize::MAX),
        })
    }

    /// The host can open its own sign-in now.
    pub(super) fn can_sign_in(&self) -> bool {
        self.hooks.browser_login && self.login_blocker.is_none()
    }
}

impl Mark {
    fn of(badge: &v1::ProviderBadge) -> Self {
        Self {
            letters: badge.letters.clone(),
            fill: Token(badge.fill_rgb),
            edge: Token(badge.edge_rgb),
            text: Token(badge.text_rgb),
        }
    }

    fn neutral() -> Self {
        Self {
            letters: "··".to_owned(),
            fill: Token(0x1E222D),
            edge: Token(0x32394B),
            text: Token(0xD5D9E4),
        }
    }
}

fn listed(snapshot: &StoreSnapshot) -> impl Iterator<Item = Arc<ProviderView>> {
    let providers = snapshot.provider_listing.providers().iter();
    providers.map(|provider| ProviderView::of(snapshot, &provider.provider_key))
}

/// The providers with a sign-in of their own, in host order.
pub(super) fn sign_in_providers(snapshot: &StoreSnapshot) -> Vec<Arc<ProviderView>> {
    listed(snapshot)
        .filter(|provider| provider.hooks.browser_login)
        .collect()
}

/// The commands whose logins a search can find and copy, in host order.
pub(super) fn terminal_commands(snapshot: &StoreSnapshot) -> Vec<String> {
    listed(snapshot)
        .filter(|provider| provider.hooks.auth_import && !provider.terminal_command.is_empty())
        .map(|provider| provider.terminal_command.clone())
        .collect()
}

#[cfg(test)]
#[path = "provider_tests.rs"]
pub(super) mod tests;
