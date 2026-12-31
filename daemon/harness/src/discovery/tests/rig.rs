//! A real daemon whose fake providers list only when the test answers them.

use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::{AdapterFamily, HomeContract, ProviderMeta};
use akort_daemon_kernel::test_support::TempDir;
use akort_provider_local_v1::provider::LocalV1Provider;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, DiscoveryAccount, DiscoveryError, DiscoveryRequest, EndpointProvider,
    IdentityExtractor, Lifecycle, ModelCatalog, Provider, ProviderSettings, RuntimeWiring,
};
use tokio::sync::mpsc;
use v1::ReceiptPhase;

use super::super::*;
use crate::daemon::{Actor, DaemonConfig};
use crate::provider_wiring::AccountPort;
use crate::provider_wiring::test_support::FakeProvider;
use crate::routing::accounts::{AccountSource, Binding, sync_routable_account_in_tx};
use crate::routing::endpoint_source::RouteEndpoints;
use crate::settle::TurnLedger;
use crate::storage::Tx;

pub(super) const LIMIT: Duration = Duration::from_secs(30);

pub(super) type Listed = Result<ModelListing, DiscoveryError>;

/// One listing the service asked for; it hangs until the test answers.
pub(super) struct Call {
    pub(super) at: Instant,
    pub(super) accounts: Vec<DiscoveryAccount>,
    pub(super) answer: oneshot::Sender<Listed>,
}

/// A fake provider whose listings the test answers.
struct Listing {
    fake: FakeProvider,
    meta: ProviderMeta,
    pub(super) calls: mpsc::UnboundedSender<Call>,
}

impl Provider for Listing {
    fn meta(&self) -> &ProviderMeta {
        &self.meta
    }
    fn home(&self) -> HomeContract {
        self.fake.home()
    }
    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        self.fake.runtime(wiring)
    }
    fn keyless(&self) -> Option<akort_providers::provider::KeylessAccount> {
        None
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        None
    }
    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        None
    }
    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        None
    }
    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
    }
    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        None
    }
    fn held(&self) -> Option<&str> {
        self.fake.held()
    }
    fn models(&self) -> &dyn ModelCatalog {
        self
    }
}

impl ModelCatalog for Listing {
    fn preferred(&self) -> &'static [&'static str] {
        &[]
    }
    fn discover<'a>(&'a self, request: &'a DiscoveryRequest) -> Io<'a, Listed> {
        Box::pin(async move {
            let (answer, answered) = oneshot::channel();
            let _ = self.calls.send(Call {
                at: Instant::now(),
                accounts: request.accounts.clone(),
                answer,
            });
            answered
                .await
                .unwrap_or_else(|_| Err(DiscoveryError("nobody answered".into())))
        })
    }
}

pub(super) fn listing(keys: &[&str]) -> ModelListing {
    let rows: Vec<_> = keys.iter().map(|key| (*key, *key)).collect();
    ModelListing::from_table(&rows)
}

pub(super) struct Rig {
    dir: TempDir,
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) registry: Arc<ProviderRegistry>,
    pub(super) sync: Option<HarnessSync>,
    pub(super) calls: mpsc::UnboundedReceiver<Call>,
}

impl Rig {
    /// "claude" and "local-v1" can list; "codex" never gets an account; "opencode" is held.
    pub(super) fn open(seeded: bool) -> Self {
        let dir = TempDir::new("harness-sync");
        let (calls_tx, calls) = mpsc::unbounded_channel();
        let provider = |harness, account, family, held: Option<&str>| {
            let mut fake = FakeProvider::new(harness, account);
            fake.held = held.map(str::to_owned);
            let meta = ProviderMeta {
                family,
                ..fake.meta().clone()
            };
            let calls = calls_tx.clone();
            Arc::new(Listing { fake, meta, calls }) as Arc<dyn Provider>
        };
        let cli = AdapterFamily::NativeCli;
        let local = AdapterFamily::LocalOpenAiCompatible;
        let registry = ProviderRegistry::from_providers(vec![
            provider("claude", "claude", cli, None),
            provider("codex", "codex", cli, None),
            provider("opencode", "opencode", cli, Some("held here")),
            provider("local-v1", "local_v1", local, None),
        ]);
        Self::with(registry.expect("registry"), dir, calls, seeded)
    }

    /// Its only provider is the real one for local endpoints.
    pub(super) fn local() -> Self {
        let local = LocalV1Provider::new(&ProviderSettings::default());
        let registry = ProviderRegistry::from_providers(vec![Arc::new(local)]);
        let (_, calls) = mpsc::unbounded_channel();
        let dir = TempDir::new("harness-sync-local");
        Self::with(registry.expect("registry"), dir, calls, false)
    }

    fn with(
        registry: ProviderRegistry,
        dir: TempDir,
        calls: mpsc::UnboundedReceiver<Call>,
        seeded: bool,
    ) -> Self {
        let registry = Arc::new(registry);
        let daemon = open_daemon(&dir, &registry, seeded);
        Self {
            dir,
            daemon,
            registry,
            sync: None,
            calls,
        }
    }

    pub(super) async fn started() -> Self {
        let mut rig = Self::open(false);
        rig.start().await;
        rig
    }

    pub(super) async fn start(&mut self) {
        let endpoints = self.endpoints();
        let sync = start_harness_sync(
            self.daemon.clone(),
            self.registry.clone(),
            Arc::new(crate::process::ProcfsHost),
            endpoints,
        )
        .await
        .expect("boot sync");
        self.sync = Some(sync);
    }

    pub(super) fn endpoints(&self) -> Arc<RouteEndpoints> {
        let ledger = Arc::new(TurnLedger::manual(self.daemon.clone()));
        Arc::new(RouteEndpoints::new(self.daemon.clone(), ledger))
    }

    pub(super) async fn restart(&mut self) {
        self.sync.take().expect("running").stop().await;
        self.daemon.shutdown();
        self.daemon = open_daemon(&self.dir, &self.registry, false);
        self.start().await;
    }

    pub(super) async fn write(&self, change: impl FnOnce(&mut Tx) + Send + 'static) {
        let written = self.daemon.host(move |tx| {
            change(tx);
            Ok(())
        });
        written.await.expect("writer").expect("accepted");
    }

    /// Mirrors the account the way a connected or changed account source does.
    pub(super) async fn account(&self, id: &str, provider: &str, address: &str, enabled: bool) {
        let binding = if provider == "local_v1" {
            Binding::Custom {
                base_url: address.to_owned(),
                secret_ref: None,
            }
        } else {
            let home_path = address.into();
            Binding::Local { home_path }
        };
        let row = AccountSource {
            account_id: id.to_owned(),
            provider: provider.to_owned(),
            provider_account_id: format!("own-{id}"),
            priority: 0,
            enabled,
            binding,
            client_secret_ref: None,
            generation: 1,
            label: String::new(),
        };
        self.write(move |tx| sync_routable_account_in_tx(tx, &row))
            .await;
    }

    pub(super) async fn call(&mut self) -> Call {
        let call = tokio::time::timeout(LIMIT, self.calls.recv()).await;
        call.expect("a listing starts in time").expect("open")
    }

    pub(super) async fn answer(&mut self, listed: Listed) {
        let call = self.call().await;
        call.answer.send(listed).expect("still asked");
    }

    pub(super) async fn until(&self, what: &str, holds: impl Fn(&AkortDaemon) -> bool) {
        let mut commits = crate::internal::commits(&self.daemon);
        let wait = async {
            while !holds(&self.daemon) {
                let _ = commits.recv().await;
            }
        };
        let held = tokio::time::timeout(LIMIT, wait).await;
        assert!(held.is_ok(), "never: {what}; {:?}", self.models("claude"));
    }

    pub(super) async fn until_models(&self, harness: &str, keys: &[&str]) {
        self.until("the models", |_| self.models(harness) == keys)
            .await;
    }

    pub(super) fn harness(&self, key: &str) -> v1::Harness {
        let row = self.daemon.read(|state| state.get(key).cloned());
        row.expect("registered")
    }

    pub(super) fn models(&self, harness: &str) -> Vec<String> {
        self.daemon.read(|state| {
            let rows = state.rows::<v1::Model>().values();
            rows.filter(|row| row.harness_key == harness)
                .map(|row| row.model_key.clone())
                .collect()
        })
    }

    /// Asks over the real command path and returns the request id of the accepted request.
    pub(super) async fn ask(&self, harness: &str) -> String {
        let request_id = akort_proto::new_request_id();
        let request = v1::DiscoverModelsRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: request_id.clone(),
                target: Some(v1::Target {
                    environment_id: self.daemon.environment_id().to_owned(),
                    entity_id: Some(harness.to_owned()),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: Actor::owner().device,
            }),
        };
        let receipt = self.daemon.submit(&Actor::owner(), request).await;
        assert_eq!(receipt.expect("ask").phase(), ReceiptPhase::Accepted);
        request_id
    }

    pub(super) async fn receipt(&self, request_id: &str) -> v1::Receipt {
        let env = self.daemon.environment_id().to_owned();
        let id = request_id.to_owned();
        let Actor {
            principal, device, ..
        } = Actor::owner();
        crate::internal::read_sql(&self.daemon, move |sql| {
            crate::storage::lookup_receipt(sql, &principal, &device, &env, &id)
        })
        .await
        .expect("ledger")
        .expect("receipt")
    }

    pub(super) async fn settled(&self, request_id: &str) -> v1::Receipt {
        let mut commits = crate::internal::commits(&self.daemon);
        let wait = async {
            loop {
                let receipt = self.receipt(request_id).await;
                if receipt.phase() != ReceiptPhase::Accepted {
                    return receipt;
                }
                let _ = commits.recv().await;
            }
        };
        let settled = tokio::time::timeout(LIMIT, wait).await;
        settled.expect("the request is answered in time")
    }

    /// The service handles commits in order, so an answered request proves it saw every earlier one.
    pub(super) async fn barrier(&self) {
        let asked = self.ask("codex").await;
        self.settled(&asked).await;
    }

    pub(super) async fn no_call(&mut self) {
        self.barrier().await;
        assert!(self.calls.try_recv().is_err(), "no listing may start");
    }
}

fn open_daemon(dir: &TempDir, registry: &Arc<ProviderRegistry>, seeded: bool) -> Arc<AkortDaemon> {
    let config = DaemonConfig::new(dir.0.clone())
        .with_account_providers(Arc::new(AccountPort(registry.clone())))
        .with_user_home(Some(dir.0.join("home")));
    let config = if seeded {
        config.with_atlas_seed()
    } else {
        config
    };
    AkortDaemon::open(config).expect("open daemon")
}

pub(super) fn reason(receipt: &v1::Receipt) -> &str {
    let issue = receipt.issue.as_ref().expect("an issue");
    &issue.provider.as_ref().expect("a reason").reason_code
}
