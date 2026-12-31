use std::path::Path;

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile, UncopyableTrace,
};
use akort_daemon_kernel::provider_catalog::{EndpointRules, ProviderBadge, ProviderMeta};
use akort_daemon_kernel::session::{PoolError, SessionBinding, SessionKey, SessionLaunch};
use akort_proto::v1::CapabilitySupport;

use super::*;
use crate::permission::FakeBroker;
use crate::pool::{LaunchSpec, ReattachRefused, Reattached, RuntimeClass, TerminateOutcome};
use crate::provider::{
    AuthImport, BrowserLogin, DiscoveryError, DiscoveryRequest, EndpointProvider,
    IdentityExtractor, KeylessAccount, Lifecycle, ModelCatalog, ModelListing, ProviderUnavailable,
};

const HOME: HomeContract = HomeContract::Env("QUILL_HOME");
const RULES: EndpointRules = EndpointRules {
    accepts_stored_key: true,
    custom: true,
    cliproxy: false,
};

/// Answers every hook itself, and shows only the ones switched on.
#[derive(Clone)]
struct Fake {
    meta: ProviderMeta,
    home: HomeContract,
    auth_import: bool,
    identity: bool,
    browser_login: bool,
    endpoint: bool,
    lifecycle: bool,
    held: Option<&'static str>,
    preferred: &'static [&'static str],
    runtime_key: &'static str,
}

fn fake(harness_key: &'static str, account_key: &'static str) -> Fake {
    Fake {
        meta: ProviderMeta {
            harness_key,
            account_key,
            label: "Quill",
            account_label: "Quill",
            subscription: None,
            terminal_command: Some("quill"),
            badge: ProviderBadge {
                letters: "Qu",
                fill: 0,
                edge: 0,
                text: 0,
            },
            family: AdapterFamily::NativeCli,
            turn_support: [CapabilitySupport::Unknown; 9],
            turn_notes: &[],
            seals_agent_bearer: false,
            uncopyable_traces: &[],
        },
        home: HomeContract::None,
        auth_import: false,
        identity: false,
        browser_login: false,
        endpoint: false,
        lifecycle: false,
        held: None,
        preferred: &[],
        runtime_key: harness_key,
    }
}

impl Provider for Fake {
    fn meta(&self) -> &ProviderMeta {
        &self.meta
    }
    fn home(&self) -> HomeContract {
        self.home
    }
    fn runtime(&self, _: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(FakeRuntime(self.runtime_key, RuntimeClass::Multiplexed))
    }
    fn auth_import(&self) -> Option<&dyn AuthImport> {
        self.auth_import.then_some(self as _)
    }
    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        self.identity.then_some(self as _)
    }
    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        self.browser_login.then_some(self as _)
    }
    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        self.endpoint.then_some(self as _)
    }
    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        self.lifecycle.then_some(self as _)
    }
    fn held(&self) -> Option<&str> {
        self.held
    }
    fn keyless(&self) -> Option<KeylessAccount> {
        None
    }
    fn models(&self) -> &dyn ModelCatalog {
        self
    }
}

impl ModelCatalog for Fake {
    fn preferred(&self) -> &'static [&'static str] {
        self.preferred
    }
    fn discover<'a>(
        &'a self,
        _: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(async { Err(DiscoveryError("fake".into())) })
    }
}

impl AuthImport for Fake {
    fn layout(&self) -> &'static LoginLayout {
        &LoginLayout {
            folder: &[],
            files: &[],
        }
    }
    fn candidates(&self) -> &'static [CandidateFolder] {
        &[]
    }
    fn check(&self, _: &LoginFiles) -> Result<(), &'static str> {
        Err("fake")
    }
}

impl IdentityExtractor for Fake {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }
    fn identify(
        &self,
        _: &LoginFiles,
        _: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        Err(LoginConflict("fake"))
    }
}

impl BrowserLogin for Fake {
    fn style(&self) -> LoginStyle {
        LoginStyle::OpensBrowser
    }
    fn command(&self, _: &Path) -> Result<LocalLoginCommand, ProviderUnavailable> {
        Err(ProviderUnavailable("fake".into()))
    }
    /// Unavailable on this machine, which must not hide the capability.
    fn available(&self) -> Result<(), ProviderUnavailable> {
        Err(ProviderUnavailable("fake".into()))
    }
}

impl EndpointProvider for Fake {
    fn rules(&self) -> EndpointRules {
        RULES
    }
}

impl Lifecycle for Fake {
    fn retire_for_owner<'a>(
        &'a self,
        _: &'a dyn ProcessHost,
        _: &'a SessionKey,
        _: &'a SessionBinding,
        _: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("fake")) })
    }
}

struct FakeRuntime(&'static str, RuntimeClass);

impl RuntimeAdapter for FakeRuntime {
    fn adapter_key(&self) -> &'static str {
        self.0
    }
    fn runtime_class(&self) -> RuntimeClass {
        self.1
    }
    fn spawn<'a>(
        &'a self,
        _: &'a SessionKey,
        _: &'a LaunchSpec,
        _: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("fake")) })
    }
    fn resume<'a>(
        &'a self,
        _: &'a SessionKey,
        _: &'a LaunchSpec,
        _: &'a str,
        _: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("fake")) })
    }
    fn reattach<'a>(
        &'a self,
        _: &'a SessionKey,
        _: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        unimplemented!("no test reattaches")
    }
    fn terminate<'a>(
        &'a self,
        _: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("fake")) })
    }
}

struct NoHost;

impl ProcessHost for NoHost {
    fn inspect(&self, _: u32, _: &str) -> Liveness {
        unimplemented!("no test inspects a process")
    }
}

fn wiring() -> RuntimeWiring {
    RuntimeWiring {
        host: Arc::new(NoHost),
        observer: None,
        endpoints: None,
        permissions: Arc::new(FakeBroker),
    }
}

fn registry(fakes: Vec<Fake>) -> Result<ProviderRegistry, ProviderBuildError> {
    ProviderRegistry::from_providers(fakes.into_iter().map(|f| Arc::new(f) as _).collect())
}

fn refusal(fake: Fake) -> Option<ProviderBuildError> {
    registry(vec![fake]).err()
}

#[test]
fn capabilities_follow_the_hooks_in_all_32_combinations() {
    let mut accepted = 0;
    for bits in 0..32u8 {
        let on = |bit: u8| bits & (1 << bit) != 0;
        let provider = Fake {
            auth_import: on(0),
            identity: on(1),
            browser_login: on(2),
            endpoint: on(3),
            home: if on(4) { HOME } else { HomeContract::None },
            ..fake("quill", "quill")
        };
        let login = on(0) || on(2);
        match registry(vec![provider]) {
            Err(error) if login && !on(4) => {
                assert_eq!(error, ProviderBuildError::LoginWithoutHome("quill"));
            }
            Err(error) => {
                assert!(login && !on(1), "{bits:05b} was refused: {error}");
                assert_eq!(error, ProviderBuildError::LoginWithoutIdentity("quill"));
            }
            Ok(registry) => {
                assert!(!login || (on(1) && on(4)), "{bits:05b} was accepted");
                accepted += 1;
                let [entry] = registry.catalog().entries() else {
                    panic!("one provider, one entry");
                };
                let hooks = ProviderCapabilities::from_hooks(on(0), on(1), on(2), on(3), on(4));
                assert_eq!(entry.capabilities, hooks, "{bits:05b}");
                assert_eq!(entry.endpoint, on(3).then_some(RULES));
                assert_eq!(entry.home != HomeContract::None, on(4));
            }
        }
    }
    assert_eq!(accepted, 14);
}

#[test]
fn a_lifecycle_hook_changes_no_capability() {
    let provider = Fake {
        lifecycle: true,
        ..fake("quill", "quill")
    };
    let registry = registry(vec![provider]).ok().unwrap();
    assert_eq!(
        registry.catalog().entries()[0].capabilities,
        ProviderCapabilities::from_hooks(false, false, false, false, false)
    );
}

fn held_with(auth_import: bool, browser_login: bool, held: Option<&'static str>) -> Fake {
    Fake {
        auth_import,
        browser_login,
        identity: true,
        home: HOME,
        held,
        ..fake("quill", "quill")
    }
}

#[test]
fn a_held_provider_with_an_import_is_refused() {
    let refused = Some(ProviderBuildError::HeldWithLogin("quill"));
    assert_eq!(refusal(held_with(true, false, Some("no luck"))), refused);
    assert_eq!(refusal(held_with(true, false, None)), None);
}

#[test]
fn a_held_provider_with_a_sign_in_is_refused() {
    let refused = Some(ProviderBuildError::HeldWithLogin("quill"));
    assert_eq!(refusal(held_with(false, true, Some("no luck"))), refused);
    assert_eq!(refusal(held_with(false, true, None)), None);
}

#[test]
fn a_held_provider_keeps_its_other_capabilities_and_needs_a_reason() {
    let registry = registry(vec![held_with(false, false, Some("no luck"))]);
    assert_eq!(
        registry.ok().unwrap().catalog().entries()[0].capabilities,
        ProviderCapabilities::from_hooks(false, true, false, false, true)
    );
    for reason in ["", " \n"] {
        let invalid = ProviderBuildError::InvalidMeta {
            provider: "quill",
            field: "held",
        };
        let refused = refusal(held_with(false, false, Some(reason)));
        assert_eq!(refused, Some(invalid), "{reason:?}");
    }
}

#[test]
fn an_entry_carries_the_hold_and_the_preferred_models() {
    let provider = Fake {
        held: Some("no luck"),
        preferred: &["best", "next"],
        ..fake("quill", "quill")
    };
    let registry = registry(vec![provider, fake("sable", "sable")])
        .ok()
        .unwrap();
    let [quill, sable] = registry.catalog().entries() else {
        panic!("two providers, two entries");
    };
    assert_eq!(quill.held.as_deref(), Some("no luck"));
    assert_eq!(quill.preferred_models, ["best", "next"]);
    assert_eq!(sable.held, None);
    assert!(sable.preferred_models.is_empty());
}

#[test]
fn a_blank_preferred_model_is_refused() {
    for preferred in [&[""][..], &["best", " \n"]] {
        let provider = Fake {
            preferred,
            ..fake("quill", "quill")
        };
        let invalid = ProviderBuildError::InvalidMeta {
            provider: "quill",
            field: "preferred_models",
        };
        assert_eq!(refusal(provider), Some(invalid), "{preferred:?}");
    }
}

#[test]
fn a_table_listing_keeps_every_row_in_order_and_is_complete() {
    let listing = ModelListing::from_table(&[("b", "Bee"), ("a", "Ay")]);
    let rows: Vec<_> = listing
        .models
        .iter()
        .map(|model| (model.model_key.as_str(), model.label.as_str()))
        .collect();
    assert_eq!(rows, [("b", "Bee"), ("a", "Ay")]);
    assert!(listing.degraded.is_empty());
}

#[test]
fn repeated_keys_are_refused() {
    assert_eq!(
        registry(vec![fake("a", "a1"), fake("a", "a2")]).err(),
        Some(CatalogError::DuplicateHarnessKey("a").into())
    );
    assert_eq!(
        registry(vec![fake("a", "x"), fake("b", "x")]).err(),
        Some(CatalogError::DuplicateAccountKey("x").into())
    );
}

#[test]
fn a_family_that_is_no_provider_is_refused() {
    for (family, accepted) in [
        (AdapterFamily::NativeCli, true),
        (AdapterFamily::LocalOpenAiCompatible, true),
        (AdapterFamily::CustomAcp, false),
        (AdapterFamily::Generic, false),
    ] {
        let mut provider = fake("quill", "quill");
        provider.meta.family = family;
        let invalid = ProviderBuildError::InvalidMeta {
            provider: "quill",
            field: "family",
        };
        assert_eq!(refusal(provider), (!accepted).then_some(invalid));
    }
}

#[test]
fn a_home_variable_must_be_a_shell_name() {
    let with_home = |name| Fake {
        home: HomeContract::Env(name),
        ..fake("quill", "quill")
    };
    for name in ["A", "_", "_a9", "QUILL_HOME"] {
        assert_eq!(refusal(with_home(name)), None, "{name:?}");
    }
    for name in ["", "9A", "A-B", "A B", "A=1", "A;id", "$A", "A\n", "É"] {
        let invalid = ProviderBuildError::InvalidMeta {
            provider: "quill",
            field: "home",
        };
        assert_eq!(refusal(with_home(name)), Some(invalid), "{name:?}");
    }
}

#[test]
fn a_home_argument_must_be_a_long_flag() {
    let with_home = |flag| Fake {
        home: HomeContract::Argument(flag),
        ..fake("quill", "quill")
    };
    for flag in ["--home", "--quill-dir", "--d2"] {
        assert_eq!(refusal(with_home(flag)), None, "{flag:?}");
    }
    for flag in ["", "--", "---", "-h", "home", "--a b", "--a=b", "--a;id"] {
        let invalid = ProviderBuildError::InvalidMeta {
            provider: "quill",
            field: "home",
        };
        assert_eq!(refusal(with_home(flag)), Some(invalid), "{flag:?}");
    }
}

#[test]
fn xdg_home_is_accepted_for_a_provider_with_login_hooks() {
    let provider = Fake {
        home: HomeContract::Xdg,
        auth_import: true,
        identity: true,
        browser_login: true,
        ..fake("quill", "quill")
    };
    let registry = registry(vec![provider]).ok().unwrap();
    let [entry] = registry.catalog().entries() else {
        panic!("one provider, one entry");
    };
    assert_eq!(entry.home, HomeContract::Xdg);
    assert_eq!(
        entry.capabilities,
        ProviderCapabilities::from_hooks(true, true, true, false, true)
    );
}

fn long(len: usize) -> &'static str {
    "a".repeat(len).leak()
}

#[test]
fn malformed_keys_are_refused() {
    for key in ["a", "local-v1", "local_v1", long(64)] {
        assert_eq!(refusal(fake(key, key)), None, "{key:?}");
    }
    for key in ["", "Quill", "a b", "a/b", "a.b", "é", long(65)] {
        let invalid = |provider, field| Some(ProviderBuildError::InvalidMeta { provider, field });
        assert_eq!(refusal(fake(key, "a")), invalid(key, "harness_key"));
        assert_eq!(refusal(fake("a", key)), invalid("a", "account_key"));
    }
}

#[test]
fn malformed_display_facts_are_refused() {
    let refused = |change: &dyn Fn(&mut ProviderMeta)| {
        let mut provider = fake("quill", "quill");
        change(&mut provider.meta);
        match refusal(provider)? {
            ProviderBuildError::InvalidMeta { field, .. } => Some(field),
            other => panic!("{other}"),
        }
    };
    for label in ["Q", long(256)] {
        assert_eq!(refused(&|meta| meta.label = label), None);
        assert_eq!(refused(&|meta| meta.account_label = label), None);
    }
    for label in ["", " ", long(257)] {
        assert_eq!(refused(&|meta| meta.label = label), Some("label"));
        let field = refused(&|meta| meta.account_label = label);
        assert_eq!(field, Some("account_label"));
    }
    assert_eq!(refused(&|meta| meta.badge.letters = "Éö"), None);
    for letters in ["", "Q", "Qui"] {
        let field = refused(&|meta| meta.badge.letters = letters);
        assert_eq!(field, Some("badge"), "{letters:?}");
    }
    assert_eq!(refused(&|meta| meta.turn_notes = &[("cost", "")]), None);
    for notes in [&[("Cost", "")][..], &[("cost", ""), ("memory", "")]] {
        let field = refused(&|meta| meta.turn_notes = notes);
        assert_eq!(field, Some("turn_notes"));
    }
}

#[test]
fn every_uncopyable_trace_needs_a_reason_the_owner_can_be_shown() {
    let with_reasons = |reasons: &[&'static str]| {
        let trace = |reason: &&'static str| UncopyableTrace {
            folder: CandidateFolder::Fixed(&["held"]),
            files: &["auth.json"],
            reason,
        };
        let traces: Vec<_> = reasons.iter().map(trace).collect();
        let mut provider = fake("quill", "quill");
        provider.meta.uncopyable_traces = traces.leak();
        provider
    };
    assert_eq!(refusal(with_reasons(&["it is held", long(512)])), None);
    for reason in ["", " ", long(513)] {
        let invalid = ProviderBuildError::InvalidMeta {
            provider: "quill",
            field: "uncopyable_traces",
        };
        let refused = refusal(with_reasons(&["it is held", reason]));
        assert_eq!(refused, Some(invalid), "{reason:?}");
    }
}

fn binary_provider(_: &ProviderSettings) -> Result<Arc<dyn Provider>, ProviderBuildError> {
    Ok(Arc::new(fake("quill-1", "quill_1")))
}

fn endpoint_provider(_: &ProviderSettings) -> Result<Arc<dyn Provider>, ProviderBuildError> {
    let mut provider = fake("sable-1", "sable_1");
    provider.meta.terminal_command = None;
    Ok(Arc::new(provider))
}

#[test]
fn build_refuses_a_binary_no_provider_runs() {
    let build = |harness_key: &str| {
        let settings = ProviderSettings {
            binaries: BTreeMap::from([(harness_key.to_owned(), "/bin/quill".into())]),
            ..Default::default()
        };
        ProviderRegistry::build(&settings, &[binary_provider, endpoint_provider]).err()
    };
    assert_eq!(build("quill-1"), None);
    for key in ["sable-1", "quill_1", "other"] {
        let error = build(key).unwrap();
        assert_eq!(error, ProviderBuildError::UnknownBinary(key.into()));
        assert_eq!(
            error.to_string(),
            format!("--adapter-bin: no adapter {key:?} runs a binary")
        );
    }
}

#[test]
fn build_passes_on_a_factory_failure() {
    let failing: ProviderFactory = |_| Err(ProviderBuildError::LoginWithoutHome("broken"));
    assert_eq!(
        ProviderRegistry::build(&ProviderSettings::default(), &[binary_provider, failing]).err(),
        Some(ProviderBuildError::LoginWithoutHome("broken"))
    );
}

#[test]
fn lookups_keep_the_two_keys_apart_and_the_display_order() {
    let registry = registry(vec![fake("z-1", "z_1"), fake("a-1", "a_1")])
        .ok()
        .unwrap();
    let key = |found: Option<&Arc<dyn Provider>>| found.map(|p| p.meta().harness_key);
    assert_eq!(key(registry.by_harness("a-1")), Some("a-1"));
    assert_eq!(key(registry.by_account("a_1")), Some("a-1"));
    assert_eq!(key(registry.by_harness("a_1")), None);
    assert_eq!(key(registry.by_account("a-1")), None);
    let entries = registry.catalog().entries();
    assert_eq!(entries[0].meta.harness_key, "z-1");
}

#[test]
fn runtimes_are_keyed_by_harness_and_map_wraps_each_one() {
    let registry = registry(vec![fake("z-1", "z_1"), fake("a-1", "a_1")])
        .ok()
        .unwrap();
    let table = registry.runtimes(&wiring());
    assert_eq!(table.adapter_keys().collect::<Vec<_>>(), ["a-1", "z-1"]);
    assert!(table.get("a_1").is_none());
    assert!(RuntimeTable::empty().get("a-1").is_none());

    let wrapped =
        table.map(|inner| Arc::new(FakeRuntime(inner.adapter_key(), RuntimeClass::InProcess)));
    for key in ["a-1", "z-1"] {
        let runtime = wrapped.get(key).unwrap();
        assert_eq!(runtime.adapter_key(), key);
        assert_eq!(runtime.runtime_class(), RuntimeClass::InProcess);
    }
}

#[test]
#[should_panic(expected = "another harness key")]
fn a_runtime_under_another_key_is_never_hidden() {
    let provider = Fake {
        runtime_key: "other",
        ..fake("quill", "quill")
    };
    registry(vec![provider]).ok().unwrap().runtimes(&wiring());
}
