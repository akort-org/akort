//! The open set of providers: built once from factories, with capabilities read off the hooks.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, CAPABILITY_KEYS, CatalogEntry, CatalogError, HomeContract, ProviderCapabilities,
    ProviderCatalog,
};

use crate::pool::RuntimeAdapter;
use crate::provider::{Provider, ProviderSettings, RuntimeWiring};

pub type ProviderFactory = fn(&ProviderSettings) -> Result<Arc<dyn Provider>, ProviderBuildError>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderBuildError {
    #[error(transparent)]
    Duplicate(#[from] CatalogError),
    #[error("provider {0:?} offers a login but has no isolated home to keep it in")]
    LoginWithoutHome(&'static str),
    #[error("provider {0:?} offers a login but cannot tell whose it is")]
    LoginWithoutIdentity(&'static str),
    #[error("provider {0:?} is held on this machine but still offers an import or a sign-in")]
    HeldWithLogin(&'static str),
    #[error("--adapter-bin: no adapter {0:?} runs a binary")]
    UnknownBinary(String),
    #[error("provider {provider:?} has an invalid {field}")]
    InvalidMeta {
        provider: &'static str,
        field: &'static str,
    },
}

/// The installed providers in display order, and the catalog read from them.
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn Provider>>,
    catalog: Arc<ProviderCatalog>,
}

impl ProviderRegistry {
    pub fn build(
        settings: &ProviderSettings,
        factories: &[ProviderFactory],
    ) -> Result<Self, ProviderBuildError> {
        let providers = factories
            .iter()
            .map(|factory| factory(settings))
            .collect::<Result<_, _>>()?;
        let registry = Self::from_providers(providers)?;
        for harness_key in settings.binaries.keys() {
            let entry = registry.catalog.by_harness(harness_key);
            if entry.is_none_or(|entry| entry.meta.terminal_command.is_none()) {
                return Err(ProviderBuildError::UnknownBinary(harness_key.clone()));
            }
        }
        Ok(registry)
    }

    pub fn from_providers(providers: Vec<Arc<dyn Provider>>) -> Result<Self, ProviderBuildError> {
        let entries = providers
            .iter()
            .map(|provider| catalog_entry(provider.as_ref()))
            .collect::<Result<_, _>>()?;
        let catalog = Arc::new(ProviderCatalog::new(entries)?);
        Ok(Self { providers, catalog })
    }

    pub fn by_harness(&self, harness_key: &str) -> Option<&Arc<dyn Provider>> {
        self.find(|entry| entry.meta.harness_key == harness_key)
    }

    pub fn by_account(&self, account_key: &str) -> Option<&Arc<dyn Provider>> {
        self.find(|entry| entry.meta.account_key == account_key)
    }

    pub fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }

    /// Panics when a runtime does not carry its provider's harness key, since it could never be reached.
    pub fn runtimes(&self, wiring: &RuntimeWiring) -> RuntimeTable {
        self.with_entries()
            .fold(RuntimeTable::empty(), |table, (entry, provider)| {
                let runtime = provider.runtime(wiring);
                assert_eq!(
                    runtime.adapter_key(),
                    entry.meta.harness_key,
                    "a provider built a runtime under another harness key"
                );
                table.with(runtime)
            })
    }

    fn with_entries(&self) -> impl Iterator<Item = (&CatalogEntry, &Arc<dyn Provider>)> {
        self.catalog.entries().iter().zip(&self.providers)
    }

    fn find(&self, wanted: impl Fn(&CatalogEntry) -> bool) -> Option<&Arc<dyn Provider>> {
        self.with_entries()
            .find(|(entry, _)| wanted(entry))
            .map(|(_, provider)| provider)
    }
}

fn catalog_entry(provider: &dyn Provider) -> Result<CatalogEntry, ProviderBuildError> {
    let meta = provider.meta().clone();
    let home = provider.home();
    let endpoint = provider.endpoint().map(|endpoint| endpoint.rules());
    let capabilities = ProviderCapabilities::from_hooks(
        provider.auth_import().is_some(),
        provider.identity().is_some(),
        provider.browser_login().is_some(),
        endpoint.is_some(),
        home != HomeContract::None,
    );
    let key = meta.harness_key;
    let invalid = |field| {
        Err(ProviderBuildError::InvalidMeta {
            provider: key,
            field,
        })
    };
    match meta.family {
        AdapterFamily::NativeCli | AdapterFamily::LocalOpenAiCompatible => {}
        AdapterFamily::CustomAcp | AdapterFamily::Generic => return invalid("family"),
    }
    let held = provider.held();
    let home_is_valid = match home {
        HomeContract::None | HomeContract::Xdg => true,
        HomeContract::Env(_) => home.is_shell_safe(),
        HomeContract::Argument(flag) => is_long_flag(flag),
    };
    let notes_are_known = meta
        .turn_notes
        .iter()
        .all(|(key, _)| CAPABILITY_KEYS.contains(key));
    let traces_have_reasons = meta
        .uncopyable_traces
        .iter()
        .all(|trace| is_reason(trace.reason));
    let preferred_models = provider.models().preferred();
    let preferred_are_named = preferred_models.iter().all(|key| !key.trim().is_empty());
    for (field, valid) in [
        ("preferred_models", preferred_are_named),
        ("home", home_is_valid),
        ("harness_key", is_provider_key(meta.harness_key)),
        ("account_key", is_provider_key(meta.account_key)),
        ("label", is_label(meta.label)),
        ("account_label", is_label(meta.account_label)),
        ("badge", meta.badge.letters.chars().count() == 2),
        ("turn_notes", notes_are_known),
        ("uncopyable_traces", traces_have_reasons),
        ("held", held.is_none_or(|reason| !reason.trim().is_empty())),
    ] {
        if !valid {
            return invalid(field);
        }
    }
    if capabilities.auth_import() || capabilities.browser_login() {
        if held.is_some() {
            return Err(ProviderBuildError::HeldWithLogin(key));
        }
        if !capabilities.isolated_home() {
            return Err(ProviderBuildError::LoginWithoutHome(key));
        }
        if !capabilities.identity() {
            return Err(ProviderBuildError::LoginWithoutIdentity(key));
        }
    }
    Ok(CatalogEntry {
        meta,
        capabilities,
        home,
        endpoint,
        held: held.map(str::to_owned),
        preferred_models,
    })
}

/// `--` and then letters, digits and dashes, not starting with a dash.
fn is_long_flag(flag: &str) -> bool {
    flag.strip_prefix("--").is_some_and(|name| {
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn is_provider_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn is_label(label: &str) -> bool {
    !label.trim().is_empty() && label.len() <= 256
}

fn is_reason(reason: &str) -> bool {
    !reason.trim().is_empty() && reason.len() <= 512
}

/// Open table of runtimes by harness key.
#[derive(Clone)]
pub struct RuntimeTable(BTreeMap<&'static str, Arc<dyn RuntimeAdapter>>);

impl RuntimeTable {
    pub fn empty() -> Self {
        Self(BTreeMap::new())
    }

    /// Replaces the runtime already held under the same key.
    pub fn with(mut self, adapter: Arc<dyn RuntimeAdapter>) -> Self {
        self.0.insert(adapter.adapter_key(), adapter);
        self
    }

    pub fn get(&self, harness_key: &str) -> Option<Arc<dyn RuntimeAdapter>> {
        self.0.get(harness_key).cloned()
    }

    pub fn adapter_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.0.keys().copied()
    }

    /// Wraps every runtime; each stays under the key it had.
    pub fn map(self, wrap: impl Fn(Arc<dyn RuntimeAdapter>) -> Arc<dyn RuntimeAdapter>) -> Self {
        Self(
            self.0
                .into_iter()
                .map(|(key, adapter)| (key, wrap(adapter)))
                .collect(),
        )
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod providers_tests;
