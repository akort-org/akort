use std::path::Path;
use std::sync::Arc;

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::ProviderCatalog;
use akort_daemon_routing::routing::accounts::{AccountError, Binding, NewAccount};
use akort_daemon_routing::routing::provider_port::{AccountProviders, KeylessEntry};

use super::admit_keyless_add;
use crate::daemon::test_support::account_port::LAYOUT;
use crate::routing::accounts::test_support::{Dir, Shown};
use crate::v1;

const FREE: KeylessEntry = KeylessEntry {
    account_id: "opencode-free",
    label: "OpenCode free models",
};

struct KeylessPort {
    catalog: Arc<ProviderCatalog>,
}

impl KeylessPort {
    fn shared() -> Arc<dyn AccountProviders> {
        Arc::new(Self {
            catalog: Arc::new(ProviderCatalog::default()),
        })
    }
}

impl AccountProviders for KeylessPort {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }
    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        (provider == "opencode").then_some(&LAYOUT)
    }
    fn login_candidates(&self, _: &str) -> &'static [CandidateFolder] {
        &[]
    }
    fn check_login(&self, _: &str, _: &LoginFiles) -> Result<(), &'static str> {
        Ok(())
    }
    fn side_files(&self, _: &str) -> &'static [SideFile] {
        &[]
    }
    fn identify(
        &self,
        _: &str,
        _: &LoginFiles,
        _: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        Ok(Vec::new())
    }
    fn login_style(&self, _: &str) -> Option<LoginStyle> {
        None
    }
    fn login_command(&self, _: &str, _: &Path) -> Option<Result<LocalLoginCommand, String>> {
        None
    }
    fn login_blocker(&self, _: &str) -> Option<String> {
        None
    }
    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        (provider == "opencode").then_some(FREE)
    }
}

fn keyless_request(
    provider: &str,
    id: Option<&str>,
    import_source_path: Option<&str>,
) -> v1::AddAccountSourceRequest {
    v1::AddAccountSourceRequest {
        source: Some(v1::AccountSource {
            r#ref: id.map(|id| v1::Ref {
                kind: "account_sources".into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider.into(),
            enabled: true,
            ..Default::default()
        }),
        import_source_path: import_source_path.map(str::to_owned),
        keyless: true,
        ..Default::default()
    }
}

fn local_account(provider: &str, account_id: &str, home_path: std::path::PathBuf) -> NewAccount {
    NewAccount {
        account_id: account_id.into(),
        provider: provider.into(),
        provider_account_id: String::new(),
        priority: 0,
        binding: Binding::Local { home_path },
    }
}

#[tokio::test]
async fn t19_refuses_keyless_add_for_provider_without_hook() {
    let dir = Dir::new();
    let pool = dir.pool(Arc::new(Shown::default()));
    let providers = KeylessPort::shared();
    let request = keyless_request("claude", None, None);
    let mut account = local_account("claude", "minted", pool.local_home("claude", "minted"));
    let mut label = String::new();

    let err = admit_keyless_add(&providers, &pool, &request, &mut account, &mut label)
        .await
        .expect_err("claude has no keyless hook");
    match err {
        AccountError::Invalid { field, reason } => {
            assert_eq!(field, "keyless");
            assert!(reason.contains("claude"), "unexpected reason: {reason}");
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[tokio::test]
async fn t19_refuses_keyless_add_when_home_holds_login() {
    let dir = Dir::new();
    let pool = dir.pool(Arc::new(Shown::default()));
    let providers = KeylessPort::shared();
    let (home, _) = pool.create_local_home("opencode", FREE.account_id).unwrap();
    let login_dir = home.join("kept");
    std::fs::create_dir_all(&login_dir).unwrap();
    std::fs::write(login_dir.join("first"), b"key=paid-user").unwrap();

    let request = keyless_request("opencode", Some(FREE.account_id), None);
    let mut account = local_account("opencode", FREE.account_id, home);
    let mut label = String::new();

    let err = admit_keyless_add(&providers, &pool, &request, &mut account, &mut label)
        .await
        .expect_err("logged-in home must be refused");
    match err {
        AccountError::Invalid { field, reason } => {
            assert_eq!(field, "home_path");
            assert!(reason.contains("no login"), "unexpected reason: {reason}");
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[tokio::test]
async fn t19_allows_keyless_add_for_absent_or_empty_home_and_fills_defaults() {
    let dir = Dir::new();
    let pool = dir.pool(Arc::new(Shown::default()));
    let providers = KeylessPort::shared();

    let request = keyless_request("opencode", None, None);
    let mut account = local_account("opencode", "minted", pool.local_home("opencode", "minted"));
    let mut label = String::new();

    assert!(
        admit_keyless_add(&providers, &pool, &request, &mut account, &mut label)
            .await
            .unwrap()
    );
    assert_eq!(account.account_id, FREE.account_id);
    assert_eq!(account.provider_account_id, FREE.account_id);
    assert_eq!(label, FREE.label);
    assert_eq!(
        account.binding,
        Binding::Local {
            home_path: pool.local_home("opencode", FREE.account_id),
        }
    );

    let (home, _) = pool.create_local_home("opencode", FREE.account_id).unwrap();
    let request = keyless_request("opencode", Some(FREE.account_id), None);
    let mut account = local_account("opencode", FREE.account_id, home);
    let mut label = "Custom label".to_owned();
    assert!(
        admit_keyless_add(&providers, &pool, &request, &mut account, &mut label)
            .await
            .unwrap()
    );
    assert_eq!(label, "Custom label");
}

#[tokio::test]
async fn t19_refuses_non_local_import_or_mismatched_id_and_ignores_non_keyless() {
    let dir = Dir::new();
    let pool = dir.pool(Arc::new(Shown::default()));
    let providers = KeylessPort::shared();

    let mut non_keyless = keyless_request("claude", None, None);
    non_keyless.keyless = false;
    let mut account = local_account("claude", "a1", pool.local_home("claude", "a1"));
    let mut label = String::new();
    assert!(
        !admit_keyless_add(&providers, &pool, &non_keyless, &mut account, &mut label)
            .await
            .unwrap()
    );

    let with_import = keyless_request("opencode", None, Some("/tmp/import"));
    let mut account = local_account("opencode", "minted", pool.local_home("opencode", "minted"));
    assert!(matches!(
        admit_keyless_add(&providers, &pool, &with_import, &mut account, &mut label).await,
        Err(AccountError::Invalid {
            field: "import_source_path",
            ..
        })
    ));

    let wrong_id = keyless_request("opencode", Some("other"), None);
    let mut account = local_account("opencode", "other", pool.local_home("opencode", "other"));
    assert!(matches!(
        admit_keyless_add(&providers, &pool, &wrong_id, &mut account, &mut label).await,
        Err(AccountError::Invalid {
            field: "account_id",
            ..
        })
    ));

    let non_local = keyless_request("opencode", Some(FREE.account_id), None);
    let mut custom = NewAccount {
        account_id: FREE.account_id.into(),
        provider: "opencode".into(),
        provider_account_id: FREE.account_id.into(),
        priority: 0,
        binding: Binding::Custom {
            base_url: "http://127.0.0.1:8080".into(),
            secret_ref: None,
        },
    };
    assert!(matches!(
        admit_keyless_add(&providers, &pool, &non_local, &mut custom, &mut label).await,
        Err(AccountError::Invalid { field: "kind", .. })
    ));
}
