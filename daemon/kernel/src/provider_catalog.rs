//! Plain facts about the installed providers, readable below the provider crates.

use std::collections::BTreeSet;

use akort_proto::v1::CapabilitySupport;

use crate::login_files::UncopyableTrace;

pub const CAPABILITY_KEYS: [&str; 9] = [
    "tools",
    "mcp",
    "images",
    "plan",
    "resume",
    "subagents",
    "effort",
    "cost",
    "low_memory",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterFamily {
    NativeCli,
    LocalOpenAiCompatible,
    CustomAcp,
    Generic,
}

/// Two letters and their `0xRRGGBB` colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderBadge {
    pub letters: &'static str,
    pub fill: u32,
    pub edge: u32,
    pub text: u32,
}

/// How a runtime is pointed at `$STATE_DIR/accounts/<account_key>/<id>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeContract {
    None,
    Env(&'static str),
    Argument(&'static str),
    /// Isolates via `HOME` and `XDG_{CONFIG,DATA,STATE,CACHE}_HOME` under `<home>/.xdg/*`.
    Xdg,
}

impl HomeContract {
    /// Whether an `Env` name can go into a shell script as it is: only `[A-Za-z_][A-Za-z0-9_]*` can.
    pub fn is_shell_safe(&self) -> bool {
        let Self::Env(name) = self else {
            return true;
        };
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMeta {
    /// `Harness.adapter_key`, e.g. "local-v1".
    pub harness_key: &'static str,
    /// `account_sources.provider`, e.g. "local_v1".
    pub account_key: &'static str,
    pub label: &'static str,
    /// Names an account of this provider, e.g. "Local endpoint"; usually equals `label`.
    pub account_label: &'static str,
    pub subscription: Option<&'static str>,
    /// The CLI's command name; `None` when no binary runs.
    pub terminal_command: Option<&'static str>,
    pub badge: ProviderBadge,
    pub family: AdapterFamily,
    /// In the order of [`CAPABILITY_KEYS`].
    pub turn_support: [CapabilitySupport; 9],
    /// Capability key and the reason for its support level.
    pub turn_notes: &'static [(&'static str, &'static str)],
    pub seals_agent_bearer: bool,
    /// Login files that can only be mentioned, never imported.
    pub uncopyable_traces: &'static [UncopyableTrace],
}

/// Which hooks a provider has; only the provider registry makes one, from the hooks themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapabilities {
    auth_import: bool,
    identity: bool,
    browser_login: bool,
    endpoint: bool,
    isolated_home: bool,
}

impl ProviderCapabilities {
    #[doc(hidden)]
    pub const fn from_hooks(
        auth_import: bool,
        identity: bool,
        browser_login: bool,
        endpoint: bool,
        isolated_home: bool,
    ) -> Self {
        Self {
            auth_import,
            identity,
            browser_login,
            endpoint,
            isolated_home,
        }
    }

    pub const fn auth_import(self) -> bool {
        self.auth_import
    }

    pub const fn identity(self) -> bool {
        self.identity
    }

    pub const fn browser_login(self) -> bool {
        self.browser_login
    }

    pub const fn endpoint(self) -> bool {
        self.endpoint
    }

    pub const fn isolated_home(self) -> bool {
        self.isolated_home
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointRules {
    pub accepts_stored_key: bool,
    /// Accounts may name an endpoint of their own.
    pub custom: bool,
    /// Accounts may run through a CLIProxy.
    pub cliproxy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub meta: ProviderMeta,
    pub capabilities: ProviderCapabilities,
    pub home: HomeContract,
    pub endpoint: Option<EndpointRules>,
    /// Why this machine cannot use the provider's accounts; `None` when it can.
    pub held: Option<String>,
    /// Model keys safe to pick unasked, best first.
    pub preferred_models: &'static [&'static str],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub model_key: String,
    pub label: String,
    /// Reasoning efforts the provider itself advertised, in its order; empty when it advertised none.
    pub efforts: Vec<String>,
}

/// What one account said about the models it serves, by model key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountModels {
    Exactly(BTreeSet<String>),
    /// These and maybe more.
    AtLeast(BTreeSet<String>),
    /// It did not answer, so what it said before still stands.
    Failed,
    /// It cannot be asked, so nothing is known about it.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("two providers share the harness key {0:?}")]
    DuplicateHarnessKey(&'static str),
    #[error("two providers share the account key {0:?}")]
    DuplicateAccountKey(&'static str),
}

/// The installed providers in display order.
#[derive(Debug, Clone, Default)]
pub struct ProviderCatalog(Vec<CatalogEntry>);

impl ProviderCatalog {
    pub fn new(entries: Vec<CatalogEntry>) -> Result<Self, CatalogError> {
        for (index, entry) in entries.iter().enumerate() {
            let earlier = &entries[..index];
            let CatalogEntry { meta, .. } = entry;
            if earlier
                .iter()
                .any(|e| e.meta.harness_key == meta.harness_key)
            {
                return Err(CatalogError::DuplicateHarnessKey(meta.harness_key));
            }
            if earlier
                .iter()
                .any(|e| e.meta.account_key == meta.account_key)
            {
                return Err(CatalogError::DuplicateAccountKey(meta.account_key));
            }
        }
        Ok(Self(entries))
    }

    pub fn entries(&self) -> &[CatalogEntry] {
        &self.0
    }

    pub fn by_harness(&self, harness_key: &str) -> Option<&CatalogEntry> {
        self.0.iter().find(|e| e.meta.harness_key == harness_key)
    }

    pub fn by_account(&self, account_key: &str) -> Option<&CatalogEntry> {
        self.0.iter().find(|e| e.meta.account_key == account_key)
    }

    /// Unknown harness: `true`, so its warm session is restarted instead of trusted.
    pub fn seals_agent_bearer(&self, harness_key: &str) -> bool {
        self.by_harness(harness_key)
            .is_none_or(|entry| entry.meta.seals_agent_bearer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        harness_key: &'static str,
        account_key: &'static str,
        seals_agent_bearer: bool,
    ) -> CatalogEntry {
        CatalogEntry {
            meta: ProviderMeta {
                harness_key,
                account_key,
                label: "Test",
                account_label: "Test",
                subscription: None,
                terminal_command: None,
                badge: ProviderBadge {
                    letters: "Te",
                    fill: 0,
                    edge: 0,
                    text: 0,
                },
                family: AdapterFamily::NativeCli,
                turn_support: [CapabilitySupport::Unknown; 9],
                turn_notes: &[],
                seals_agent_bearer,
                uncopyable_traces: &[],
            },
            capabilities: ProviderCapabilities::from_hooks(false, false, false, false, false),
            home: HomeContract::None,
            endpoint: None,
            held: None,
            preferred_models: &[],
        }
    }

    #[test]
    fn repeated_keys_are_refused() {
        assert_eq!(
            ProviderCatalog::new(vec![entry("a", "a1", true), entry("a", "a2", true)]).unwrap_err(),
            CatalogError::DuplicateHarnessKey("a")
        );
        assert_eq!(
            ProviderCatalog::new(vec![entry("a", "x", true), entry("b", "x", true)]).unwrap_err(),
            CatalogError::DuplicateAccountKey("x")
        );
    }

    #[test]
    fn lookups_keep_the_two_keys_apart_and_the_order() {
        let catalog =
            ProviderCatalog::new(vec![entry("z-1", "z_1", true), entry("a-1", "a_1", true)])
                .unwrap();
        let order: Vec<_> = catalog
            .entries()
            .iter()
            .map(|e| e.meta.harness_key)
            .collect();
        assert_eq!(order, ["z-1", "a-1"]);
        assert_eq!(catalog.by_harness("a-1"), catalog.by_account("a_1"));
        assert!(catalog.by_harness("a-1").is_some());
        assert!(catalog.by_harness("a_1").is_none());
        assert!(catalog.by_account("a-1").is_none());
    }

    #[test]
    fn an_unknown_harness_seals_its_bearer() {
        let catalog = ProviderCatalog::new(vec![
            entry("open", "open", false),
            entry("shut", "shut", true),
        ])
        .unwrap();
        assert!(!catalog.seals_agent_bearer("open"));
        assert!(catalog.seals_agent_bearer("shut"));
        assert!(catalog.seals_agent_bearer("unknown"));
        assert!(ProviderCatalog::default().seals_agent_bearer("open"));
    }

    #[test]
    fn each_capability_reads_its_own_hook() {
        for hook in 0..5 {
            let on = |index| index == hook;
            let caps = ProviderCapabilities::from_hooks(on(0), on(1), on(2), on(3), on(4));
            let read = [
                caps.auth_import(),
                caps.identity(),
                caps.browser_login(),
                caps.endpoint(),
                caps.isolated_home(),
            ];
            assert_eq!(read, std::array::from_fn(on));
        }
    }

    #[test]
    fn xdg_home_contract_is_shell_safe() {
        assert!(HomeContract::Xdg.is_shell_safe());
    }
}
