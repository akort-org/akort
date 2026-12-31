//! The one trait a provider implements, its optional hooks, and what they are built from.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_containment::process::ProcessHost;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::{
    AccountModels, DiscoveredModel, EndpointRules, HomeContract, ProviderMeta,
};
use akort_daemon_kernel::session::{PoolError, SessionBinding, SessionKey};
use akort_daemon_kernel::state::AccountEndpoint;

use crate::permission::PermissionBroker;
use crate::pool::{RuntimeAdapter, TerminateOutcome, TurnObserver};
use crate::shim::McpBridge;

/// No method has a default body: a new provider does not compile until it answers every hook.
pub trait Provider: Send + Sync + 'static {
    fn meta(&self) -> &ProviderMeta;
    fn home(&self) -> HomeContract;
    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter>;
    fn auth_import(&self) -> Option<&dyn AuthImport>;
    fn identity(&self) -> Option<&dyn IdentityExtractor>;
    fn browser_login(&self) -> Option<&dyn BrowserLogin>;
    fn endpoint(&self) -> Option<&dyn EndpointProvider>;
    fn lifecycle(&self) -> Option<&dyn Lifecycle>;
    /// Why this machine cannot use the provider's accounts, in words for the owner; `None` when it can.
    fn held(&self) -> Option<&str>;
    /// The account that works without any login; `None` when the provider has none.
    fn keyless(&self) -> Option<KeylessAccount>;
    fn models(&self) -> &dyn ModelCatalog;
}

pub trait ModelCatalog: Send + Sync {
    /// Models safe to pick unasked, best first; never a scarce or top-price one.
    fn preferred(&self) -> &'static [&'static str];
    fn discover<'a>(
        &'a self,
        request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>>;
}

#[derive(Clone)]
pub struct DiscoveryAccount {
    pub account_key: String,
    pub endpoint: Option<AccountEndpoint>,
    pub home: Option<PathBuf>,
}

#[derive(Clone)]
pub struct DiscoveryRequest {
    pub host: Arc<dyn ProcessHost>,
    /// Usable accounts only.
    pub accounts: Vec<DiscoveryAccount>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelListing {
    pub models: Vec<DiscoveredModel>,
    /// Per problem, why the list may be incomplete; the caller warns with it.
    pub degraded: Vec<String>,
    /// What each asked account serves, by account key; `None` when every account serves all of `models`.
    pub accounts: Option<BTreeMap<String, AccountModels>>,
}

impl ModelListing {
    /// A complete listing of `(model_key, label)` rows.
    pub fn from_table(table: &[(&str, &str)]) -> Self {
        let model = |&(model_key, label): &(&str, &str)| DiscoveredModel {
            model_key: model_key.to_owned(),
            label: label.to_owned(),
            efforts: Vec::new(),
        };
        Self {
            models: table.iter().map(model).collect(),
            degraded: Vec::new(),
            accounts: None,
        }
    }
}

/// No models at all; never quotes secrets or endpoint addresses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DiscoveryError(pub String);

/// An account the owner can add without signing in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeylessAccount {
    /// The account's id, e.g. "opencode-free".
    pub account_id: &'static str,
    pub label: &'static str,
}

/// A login a provider worked out from more than its plain files.
#[derive(Debug)]
pub struct DerivedLogin {
    /// Under the names of [`AuthImport::layout`].
    pub files: LoginFiles,
    /// Changes with every sign-in, one with the same key included.
    pub mark: [u8; 32],
}

/// Describes a login that can be copied from a folder; the account engine does the copying.
pub trait AuthImport: Send + Sync {
    fn layout(&self) -> &'static LoginLayout;
    /// Best first.
    fn candidates(&self) -> &'static [CandidateFolder];
    /// The reason never quotes file bytes.
    fn check(&self, files: &LoginFiles) -> Result<(), &'static str>;
    /// The login in `folder` when its files alone do not decide it; `Ok(None)` when they do, as for most providers.
    #[cfg(unix)]
    fn derived(
        &self,
        _folder: std::os::fd::BorrowedFd<'_>,
    ) -> Result<Option<DerivedLogin>, &'static str> {
        Ok(None)
    }
}

pub trait IdentityExtractor: Send + Sync {
    fn side_files(&self) -> &'static [SideFile];
    /// Every key, strongest first.
    fn identify(
        &self,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict>;
}

pub trait BrowserLogin: Send + Sync {
    fn style(&self) -> LoginStyle;
    fn command(&self, home: &Path) -> Result<LocalLoginCommand, ProviderUnavailable>;
    /// Whether `command` could run here, without a home and without logging a choice.
    fn available(&self) -> Result<(), ProviderUnavailable>;
}

pub trait EndpointProvider: Send + Sync {
    fn rules(&self) -> EndpointRules;
}

pub trait Lifecycle: Send + Sync {
    /// Owner-authorized retirement of one exact binding that `reattach` refused with `Mismatch`.
    fn retire_for_owner<'a>(
        &'a self,
        host: &'a dyn ProcessHost,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
        external_session_id: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>>;
}

/// Actionable text, shown to the owner.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct ProviderUnavailable(pub String);

/// Known before the daemon opens.
#[derive(Debug, Clone, Default)]
pub struct ProviderSettings {
    pub state_dir: Option<PathBuf>,
    pub mcp_bridge: Option<McpBridge>,
    pub bridge_path: Option<PathBuf>,
    pub shim_binary: Option<PathBuf>,
    pub containment: ContainmentPolicy,
    pub egress_proxy: bool,
    /// `--adapter-bin`, by harness key.
    pub binaries: BTreeMap<String, PathBuf>,
    pub user_home: Option<PathBuf>,
    pub search_path: Option<OsString>,
}

/// Known once the daemon runs.
pub struct RuntimeWiring {
    pub host: Arc<dyn ProcessHost>,
    pub observer: Option<Arc<dyn TurnObserver>>,
    pub endpoints: Option<Arc<dyn EndpointSource>>,
    pub permissions: Arc<dyn PermissionBroker>,
}

/// The account's endpoint is not the one the dispatch gate admitted the turn to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("its endpoint changed after the turn was admitted; not sent")]
pub struct RouteMoved;

/// The route endpoint of an account, keyed explicitly by the account; `None` means the account has no route.
pub trait EndpointSource: Send + Sync {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint>;

    /// The endpoint one delivery may use; a source that knows what the dispatch gate admitted `intent_key` to refuses any other.
    fn admitted_endpoint(
        &self,
        account_key: &str,
        _intent_key: &str,
    ) -> Result<Option<AccountEndpoint>, RouteMoved> {
        Ok(self.endpoint(account_key))
    }

    /// What to do about an account without an endpoint, when the source knows more than that it has none.
    fn refusal(&self, _account_key: &str) -> Option<&'static str> {
        None
    }

    /// Bumped on every route change of `account_key`, so a probe can tell A→B→A from no change; back it with `AccountMeta.probe_epoch` or a route counter.
    fn route_epoch(&self, _account_key: &str) -> u64 {
        0
    }
}
