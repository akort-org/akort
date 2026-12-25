//! What the host says about its providers, in the words every view uses.

use akort_client::{ProviderListing, StoreSnapshot};

use crate::v1;

#[doc(hidden)]
pub fn normalize_account_harness(harness_key: &str) -> String {
    akort_client::account_provider(harness_key.trim()).to_owned()
}

/// The host's descriptor for either spelling of a provider's key.
#[doc(hidden)]
pub fn descriptor<'a>(
    snapshot: &'a StoreSnapshot,
    key: &str,
) -> Option<&'a v1::ProviderDescriptor> {
    snapshot.provider_listing.find(key.trim())
}

/// The host's name for the provider; the raw key when the host does not describe it. Never empty for a non-empty key.
#[doc(hidden)]
pub fn provider_title(snapshot: &StoreSnapshot, key: &str) -> String {
    text_or_key(snapshot, key, |provider| &provider.label)
}

/// What an account of the provider is called ("Local endpoint"); the raw key when the host does not say.
#[doc(hidden)]
pub fn account_title(snapshot: &StoreSnapshot, key: &str) -> String {
    text_or_key(snapshot, key, |provider| &provider.account_label)
}

fn text_or_key(
    snapshot: &StoreSnapshot,
    key: &str,
    text: impl Fn(&v1::ProviderDescriptor) -> &str,
) -> String {
    let text = descriptor(snapshot, key).map(|provider| text(provider).trim());
    text.filter(|text| !text.is_empty())
        .unwrap_or(key)
        .to_owned()
}

/// All false when the host sent none.
#[doc(hidden)]
pub fn hooks(d: &v1::ProviderDescriptor) -> v1::ProviderHooks {
    d.hooks.unwrap_or_default()
}

/// Takes accounts: by a copied login, a sign-in or an endpoint.
#[doc(hidden)]
pub fn takes_accounts(d: &v1::ProviderDescriptor) -> bool {
    let hooks = hooks(d);
    hooks.auth_import || hooks.browser_login || hooks.endpoint
}

/// Why this machine cannot use the provider's accounts, in the host's words; `None` for one that takes accounts or gives no reason.
#[doc(hidden)]
pub fn held_reason(d: &v1::ProviderDescriptor) -> Option<&str> {
    let reason = d.login_blocker.as_str();
    (!takes_accounts(d) && !reason.trim().is_empty()).then_some(reason)
}

/// The providers this machine cannot use, in host order; they are shown and never offered.
#[doc(hidden)]
pub fn held_providers(snapshot: &StoreSnapshot) -> impl Iterator<Item = &v1::ProviderDescriptor> {
    let providers = snapshot.provider_listing.providers().iter();
    providers.filter(|provider| held_reason(provider).is_some())
}

/// The providers that take accounts, in host order.
#[doc(hidden)]
pub fn account_providers(
    snapshot: &StoreSnapshot,
) -> impl Iterator<Item = &v1::ProviderDescriptor> {
    let providers = snapshot.provider_listing.providers().iter();
    providers.filter(|provider| takes_accounts(provider))
}

/// Why no provider can be offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum ListingNotice {
    Loading,
    HostTooOld,
    Denied,
}

/// `None` when the host's list is there.
#[doc(hidden)]
pub fn listing_notice(listing: &ProviderListing) -> Option<ListingNotice> {
    match listing {
        ProviderListing::Unloaded => Some(ListingNotice::Loading),
        ProviderListing::HostTooOld => Some(ListingNotice::HostTooOld),
        ProviderListing::Denied => Some(ListingNotice::Denied),
        ProviderListing::Ready { .. } => None,
    }
}

impl ListingNotice {
    #[doc(hidden)]
    pub fn text(self) -> &'static str {
        match self {
            Self::Loading => "Loading providers…",
            Self::HostTooOld => {
                "This host runs an older Akort that does not list its providers. Update it to add accounts."
            }
            Self::Denied => "This device cannot manage accounts on this host.",
        }
    }
}

/// Says how many of the host's providers were unreadable, when any were.
#[doc(hidden)]
pub fn dropped_notice(listing: &ProviderListing) -> Option<String> {
    let ProviderListing::Ready { dropped, .. } = listing else {
        return None;
    };
    match dropped {
        0 => None,
        1 => Some("Akort could not read 1 provider this host lists.".to_owned()),
        n => Some(format!(
            "Akort could not read {n} providers this host lists."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(
        key: &str,
        label: &str,
        hooks: Option<v1::ProviderHooks>,
    ) -> v1::ProviderDescriptor {
        v1::ProviderDescriptor {
            provider_key: key.to_owned(),
            harness_key: key.replace('_', "-"),
            label: label.to_owned(),
            account_label: format!("{label} account"),
            hooks,
            ..Default::default()
        }
    }

    fn ready(providers: Vec<v1::ProviderDescriptor>, dropped: usize) -> StoreSnapshot {
        StoreSnapshot {
            provider_listing: ProviderListing::Ready {
                providers: providers.into(),
                dropped,
            },
            ..Default::default()
        }
    }

    #[test]
    fn a_provider_is_found_by_either_spelling() {
        let snapshot = ready(vec![provider("local_v1", "Local /v1", None)], 0);
        for key in ["local_v1", "local-v1", " local-v1 "] {
            assert_eq!(provider_title(&snapshot, key), "Local /v1");
            assert_eq!(account_title(&snapshot, key), "Local /v1 account");
        }
    }

    #[test]
    fn a_provider_without_a_name_is_shown_by_its_key() {
        let mut unnamed = provider("blank", " ", None);
        unnamed.account_label.clear();
        let snapshot = ready(vec![unnamed], 0);
        for key in ["blank", "local-v1", "somebody"] {
            assert_eq!(provider_title(&snapshot, key), key);
            assert_eq!(account_title(&snapshot, key), key);
        }
        assert_eq!(provider_title(&StoreSnapshot::default(), "codex"), "codex");
    }

    #[test]
    fn account_providers_keep_the_hosts_order_and_need_a_hook() {
        let with = |edit: fn(&mut v1::ProviderHooks)| {
            let mut hooks = v1::ProviderHooks::default();
            edit(&mut hooks);
            Some(hooks)
        };
        let snapshot = ready(
            vec![
                provider("endpoint", "E", with(|h| h.endpoint = true)),
                provider("silent", "S", None),
                provider("login", "L", with(|h| h.browser_login = true)),
                provider("identity", "I", with(|h| h.identity = true)),
                provider("import", "M", with(|h| h.auth_import = true)),
            ],
            0,
        );
        let keys: Vec<_> = account_providers(&snapshot)
            .map(|provider| provider.provider_key.as_str())
            .collect();
        assert_eq!(keys, ["endpoint", "login", "import"]);
        let silent = descriptor(&snapshot, "silent").expect("listed");
        assert_eq!(hooks(silent), v1::ProviderHooks::default());
    }

    #[test]
    fn only_a_provider_that_takes_no_accounts_and_says_why_is_held() {
        let hooks = |edit: fn(&mut v1::ProviderHooks)| {
            let mut hooks = v1::ProviderHooks {
                identity: true,
                isolated_home: true,
                ..Default::default()
            };
            edit(&mut hooks);
            Some(hooks)
        };
        let blocked = |key: &str, hooks, reason: &str| v1::ProviderDescriptor {
            login_blocker: reason.to_owned(),
            ..provider(key, key, hooks)
        };
        let reason = "Needs a tool. Install it.";
        let snapshot = ready(
            vec![
                blocked("login", hooks(|h| h.browser_login = true), reason),
                blocked("held", hooks(|_| {}), reason),
                blocked("import", hooks(|h| h.auth_import = true), reason),
                blocked("endpoint", hooks(|h| h.endpoint = true), reason),
                blocked("silent", hooks(|_| {}), " "),
                blocked("bare", None, reason),
            ],
            0,
        );
        let held: Vec<_> = held_providers(&snapshot)
            .map(|provider| (provider.provider_key.as_str(), held_reason(provider)))
            .collect();
        assert_eq!(held, [("held", Some(reason)), ("bare", Some(reason))]);
        assert!(account_providers(&snapshot).all(|provider| held_reason(provider).is_none()));
    }

    #[test]
    fn every_missing_provider_list_has_its_own_notice() {
        let text = |listing| listing_notice(&listing).map(ListingNotice::text);
        assert_eq!(text(ProviderListing::Unloaded), Some("Loading providers…"));
        assert_eq!(
            text(ProviderListing::HostTooOld),
            Some(
                "This host runs an older Akort that does not list its providers. Update it to add accounts."
            )
        );
        assert_eq!(
            text(ProviderListing::Denied),
            Some("This device cannot manage accounts on this host.")
        );
        assert_eq!(text(ready(Vec::new(), 2).provider_listing), None);
    }

    #[test]
    fn unreadable_providers_are_counted() {
        let text = |dropped| dropped_notice(&ready(Vec::new(), dropped).provider_listing);
        assert_eq!(text(0), None);
        assert_eq!(
            text(1).as_deref(),
            Some("Akort could not read 1 provider this host lists.")
        );
        assert_eq!(
            text(3).as_deref(),
            Some("Akort could not read 3 providers this host lists.")
        );
        assert_eq!(dropped_notice(&ProviderListing::Denied), None);
    }
}
