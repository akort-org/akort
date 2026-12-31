//! A daemon on a fake port whose `claude` and `opencode` run through a CLIProxy, and a vault that can stop between two steps.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_kernel::provider_catalog::{EndpointRules, ProviderCatalog};
use akort_daemon_routing::routing::provider_port::{AccountProviders, KeylessEntry};
use zeroize::Zeroizing;

use super::writer_read;
use crate::Io;
use crate::daemon::test_support::account_port::{FakeAccountPort, LAYOUT};
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::error::DaemonError;
use crate::fixture::ids;
use crate::mesh::credentials::CredentialConfig;
use crate::routing::accounts::{AccountSource, get};
use crate::test_support::TempDir;
use crate::v1;

pub(super) const FREE: KeylessEntry = KeylessEntry {
    account_id: "opencode-free",
    label: "Free models",
};

struct Port {
    inner: FakeAccountPort,
    catalog: Arc<ProviderCatalog>,
}

impl Port {
    fn new() -> Self {
        let inner = FakeAccountPort::signing_in("exit 0");
        let mut entries = inner.catalog().entries().to_vec();
        for entry in &mut entries {
            if entry.meta.account_key != "local_v1" {
                entry.endpoint = Some(EndpointRules {
                    accepts_stored_key: false,
                    custom: false,
                    cliproxy: true,
                });
            }
        }
        let catalog = Arc::new(ProviderCatalog::new(entries).expect("the keys differ"));
        Self { inner, catalog }
    }
}

impl AccountProviders for Port {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        matches!(provider, "claude" | "opencode").then_some(&LAYOUT)
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        self.inner.login_candidates(provider)
    }

    fn check_login(&self, provider: &str, files: &LoginFiles) -> Result<(), &'static str> {
        self.inner.check_login(provider, files)
    }

    fn side_files(&self, provider: &str) -> &'static [SideFile] {
        self.inner.side_files(provider)
    }

    fn identify(
        &self,
        provider: &str,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        self.inner.identify(provider, files, side)
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        self.inner.login_style(provider)
    }

    fn login_command(
        &self,
        provider: &str,
        home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>> {
        self.inner.login_command(provider, home)
    }

    fn login_blocker(&self, provider: &str) -> Option<String> {
        self.inner.login_blocker(provider)
    }

    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        (provider == "opencode").then_some(FREE)
    }
}

type Hook = Box<dyn FnOnce() -> Result<(), DaemonError> + Send>;

/// Runs a hook once: `after_put` when the entry is written, `before_delete` while the entry still exists.
#[derive(Default)]
pub(super) struct HookVault {
    pub(super) inner: Arc<MemoryVault>,
    pub(super) puts: AtomicUsize,
    after_put: Mutex<Option<Hook>>,
    before_delete: Mutex<Option<Hook>>,
}

impl HookVault {
    pub(super) fn after_put(
        &self,
        hook: impl FnOnce() -> Result<(), DaemonError> + Send + 'static,
    ) {
        *self.after_put.lock().unwrap() = Some(Box::new(hook));
    }

    pub(super) fn before_delete(
        &self,
        hook: impl FnOnce() -> Result<(), DaemonError> + Send + 'static,
    ) {
        *self.before_delete.lock().unwrap() = Some(Box::new(hook));
    }
}

fn run(hook: &Mutex<Option<Hook>>) -> Result<(), DaemonError> {
    let hook = hook.lock().unwrap().take();
    hook.map_or(Ok(()), |hook| hook())
}

impl SecretVault for HookVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.puts.fetch_add(1, Ordering::SeqCst);
            self.inner.put(key, secret).await?;
            run(&self.after_put)
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        self.inner.get(key)
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            run(&self.before_delete)?;
            self.inner.delete(key).await
        })
    }
}

pub(super) struct Rig {
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) vault: Arc<HookVault>,
    pub(super) state: PathBuf,
    _dir: TempDir,
}

impl Rig {
    pub(super) fn new() -> Self {
        let dir = TempDir::new("account-keys");
        let root = std::fs::canonicalize(&dir.0).unwrap();
        let (state, user) = (root.join("state"), root.join("user"));
        std::fs::create_dir_all(&user).unwrap();
        let vault = Arc::new(HookVault::default());
        let config = DaemonConfig::new(&state)
            .with_environment(ids::ENV_LOCAL, "Local")
            .with_account_providers(Arc::new(Port::new()))
            .with_user_home(Some(user))
            .with_credentials(CredentialConfig {
                vault: Some(vault.clone()),
                token_endpoint: None,
            });
        Self {
            daemon: AkortDaemon::open(config).expect("open daemon"),
            vault,
            state,
            _dir: dir,
        }
    }

    pub(super) async fn add(&self, source: v1::AccountSource, keyless: bool) -> v1::Receipt {
        let request = v1::AddAccountSourceRequest {
            meta: meta(),
            source: Some(source),
            keyless,
            ..Default::default()
        };
        let added = self.daemon.submit(&Actor::owner(), request).await;
        added.expect("submit add")
    }

    pub(super) async fn update(&self, source: v1::AccountSource) -> v1::Receipt {
        let request = v1::UpdateAccountSourceRequest {
            meta: meta(),
            source: Some(source),
        };
        let updated = self.daemon.submit(&Actor::owner(), request).await;
        updated.expect("submit update")
    }

    pub(super) async fn row(&self, id: &str) -> Option<AccountSource> {
        let id = id.to_owned();
        let row = writer_read(&self.daemon, move |sql| get(sql, &id)).await;
        row.expect("read the account")
    }

    pub(super) async fn sql(&self, batch: &'static str) {
        let written = self.daemon.host(move |tx| {
            tx.sql.execute_batch(batch).expect("run the batch");
            Ok(())
        });
        written.await.expect("the writer runs").expect("commit");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

fn meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id: Actor::owner().device,
    })
}

pub(super) fn local_source(provider: &str, id: &str) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: provider.into(),
        enabled: true,
        upstream_identity: format!("local:{provider}:{id}"),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    }
}

pub(super) fn completed(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Completed as i32)
}

pub(super) fn rejected(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
}
