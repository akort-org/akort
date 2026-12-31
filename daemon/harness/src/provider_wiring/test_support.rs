use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::v1::CapabilitySupport;
use akort_providers::pool::{
    FakeAdapter, PoolError, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey,
    TerminateOutcome,
};
use akort_providers::provider::{
    AuthImport, BrowserLogin, DiscoveryError, DiscoveryRequest, EndpointProvider,
    IdentityExtractor, Lifecycle, ModelCatalog, ModelListing, Provider, ProviderUnavailable,
    RuntimeWiring,
};
use akort_providers::registry::ProviderRegistry;

use crate::process::ProcessHost;

/// Shows a hook only when its field is set.
pub(crate) struct FakeProvider {
    meta: ProviderMeta,
    pub(crate) candidates: Option<&'static [CandidateFolder]>,
    /// What the browser login says is wrong with this machine.
    pub(crate) blocker: Option<String>,
    pub(crate) held: Option<String>,
    pub(crate) retirement: Option<Result<TerminateOutcome, PoolError>>,
    retired: Arc<AtomicUsize>,
}

impl FakeProvider {
    pub(crate) fn new(harness_key: &'static str, account_key: &'static str) -> Self {
        Self {
            meta: ProviderMeta {
                harness_key,
                account_key,
                label: "Fake",
                account_label: "Fake",
                subscription: None,
                terminal_command: None,
                badge: ProviderBadge {
                    letters: "Fa",
                    fill: 0,
                    edge: 0,
                    text: 0,
                },
                family: AdapterFamily::NativeCli,
                turn_support: [CapabilitySupport::Unknown; 9],
                turn_notes: &[],
                seals_agent_bearer: true,
                uncopyable_traces: &[],
            },
            candidates: None,
            blocker: None,
            held: None,
            retirement: None,
            retired: Arc::default(),
        }
    }

    /// Counts the calls of the retirement hook.
    pub(crate) fn retirements(&self) -> Arc<AtomicUsize> {
        self.retired.clone()
    }

    pub(crate) fn registry(self) -> Arc<ProviderRegistry> {
        Arc::new(ProviderRegistry::from_providers(vec![Arc::new(self)]).unwrap())
    }
}

impl Provider for FakeProvider {
    fn meta(&self) -> &ProviderMeta {
        &self.meta
    }
    fn home(&self) -> HomeContract {
        HomeContract::Env("FAKE_HOME")
    }
    fn runtime(&self, _: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(FakeAdapter::new(
            self.meta.harness_key,
            RuntimeClass::Multiplexed,
        ))
    }
    fn keyless(&self) -> Option<akort_providers::provider::KeylessAccount> {
        None
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        self.candidates.is_some().then_some(self as _)
    }
    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        Some(self)
    }
    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        self.blocker.is_some().then_some(self as _)
    }
    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
    }
    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        self.retirement.is_some().then_some(self as _)
    }
    fn held(&self) -> Option<&str> {
        self.held.as_deref()
    }
    fn models(&self) -> &dyn ModelCatalog {
        self
    }
}

impl ModelCatalog for FakeProvider {
    fn preferred(&self) -> &'static [&'static str] {
        &[]
    }
    fn discover<'a>(
        &'a self,
        _: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(async { Err(DiscoveryError("the fake lists no models".into())) })
    }
}

impl AuthImport for FakeProvider {
    fn layout(&self) -> &'static LoginLayout {
        &LoginLayout {
            folder: &[],
            files: &[],
        }
    }
    fn candidates(&self) -> &'static [CandidateFolder] {
        self.candidates.expect("the import hook is on")
    }
    fn check(&self, _: &LoginFiles) -> Result<(), &'static str> {
        Ok(())
    }
}

impl IdentityExtractor for FakeProvider {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }
    fn identify(
        &self,
        _: &LoginFiles,
        _: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        Ok(Vec::new())
    }
}

impl BrowserLogin for FakeProvider {
    fn style(&self) -> LoginStyle {
        LoginStyle::OpensBrowser
    }
    fn command(&self, _: &Path) -> Result<LocalLoginCommand, ProviderUnavailable> {
        Err(ProviderUnavailable(
            self.blocker.clone().expect("the login hook is on"),
        ))
    }
    fn available(&self) -> Result<(), ProviderUnavailable> {
        self.command(Path::new("")).map(drop)
    }
}

impl Lifecycle for FakeProvider {
    fn retire_for_owner<'a>(
        &'a self,
        _: &'a dyn ProcessHost,
        _: &'a SessionKey,
        _: &'a SessionBinding,
        _: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.retired.fetch_add(1, Ordering::SeqCst);
        let outcome = self.retirement.clone().expect("the retirement hook is on");
        Box::pin(async move { outcome })
    }
}
