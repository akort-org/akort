use std::collections::BTreeMap;

use zeroize::Zeroizing;

use akort_daemon_runtime::mesh::credentials::{CredentialConfig, LeaseStore};

use super::*;
use crate::error::DaemonError;
use crate::state::SecretRef;

/// A vault whose every write fails, so a provisioning put never lands.
struct PutFails(MemoryVault);

impl SecretVault for PutFails {
    fn put<'a>(&'a self, _: &'a str, _: &'a [u8]) -> crate::Io<'a, Result<(), DaemonError>> {
        Box::pin(async { Err(DaemonError::Invalid("write refused".into())) })
    }
    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> crate::Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        self.0.get(key)
    }
    fn delete<'a>(&'a self, key: &'a str) -> crate::Io<'a, Result<(), DaemonError>> {
        self.0.delete(key)
    }
}

/// A vault whose every read fails with a distinctive backend error.
struct GetFails(MemoryVault);

const BACKEND_DETAIL: &str = "secret-keychain-backend-detail";

impl SecretVault for GetFails {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> crate::Io<'a, Result<(), DaemonError>> {
        self.0.put(key, secret)
    }
    fn get<'a>(
        &'a self,
        _: &'a str,
    ) -> crate::Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async { Err(DaemonError::Invalid(BACKEND_DETAIL.into())) })
    }
    fn delete<'a>(&'a self, key: &'a str) -> crate::Io<'a, Result<(), DaemonError>> {
        self.0.delete(key)
    }
}

struct NoForge;

impl ForgeClient for NoForge {
    fn pull_request<'a>(
        &'a self,
        _: &'a ForgeToken,
        _: &'a str,
        _: u64,
    ) -> crate::Io<'a, Result<ForgePr, ForgeError>> {
        Box::pin(async { Err(ForgeError::Unauthorized) })
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn github(secret: SecretRef) -> BTreeMap<String, SecretRef> {
    BTreeMap::from([(GITHUB.to_owned(), secret)])
}

#[tokio::test]
async fn without_a_vault_nothing_provisions_and_status_says_so() {
    let scratch = Scratch::new("no-vault");
    let daemon = crate::domain_tests::open(DaemonConfig::new(scratch.0.join("state"))).unwrap();
    daemon
        .mesh()
        .replace_credentials(Arc::new(LeaseStore::new(None)));
    let path = scratch.token_file(TOKEN);

    let error = provision_forge_tokens(&daemon, &github(SecretRef::File(path)))
        .await
        .expect_err("no vault");
    assert!(error.contains("vault is unavailable"), "{error}");
    assert!(!error.contains(TOKEN));
    assert_eq!(
        crate::pr_poller::credential_status(&daemon).await,
        ForgeCredentialStatus::VaultUnavailable
    );
    assert_eq!(
        forge_credential_status(&daemon, GITHUB).await,
        ForgeCredentialStatus::VaultUnavailable
    );
}

#[tokio::test]
async fn a_failed_put_leaves_the_prior_record_untouched() {
    for prior in [Some("ghp_PRIORtoken"), None] {
        let scratch = Scratch::new("put-fails");
        let vault = Arc::new(PutFails(MemoryVault::new()));
        if let Some(prior) = prior {
            vault
                .0
                .put(&token_key(GITHUB), prior.as_bytes())
                .await
                .unwrap();
        }
        let daemon = crate::domain_tests::open(
            DaemonConfig::new(scratch.0.join("state")).with_credentials(CredentialConfig {
                vault: Some(vault.clone()),
                ..Default::default()
            }),
        )
        .unwrap();
        let path = scratch.token_file(TOKEN);

        let error = crate::pr_poller::provision_token(&daemon, &SecretRef::File(path))
            .await
            .expect_err("put fails");
        assert!(!error.contains(TOKEN), "{error}");
        assert!(!error.contains("write refused"), "{error}");
        let stored = vault.0.get(&token_key(GITHUB)).await.unwrap();
        assert_eq!(
            stored.as_deref().map(|b| &b[..]),
            prior.map(str::as_bytes),
            "{prior:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_vault_read_never_echoes_the_backend_detail() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();

    let scratch = Scratch::new("get-fails");
    let vault = Arc::new(GetFails(MemoryVault::new()));
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(scratch.0.join("state")).with_credentials(CredentialConfig {
            vault: Some(vault.clone()),
            ..Default::default()
        }),
    )
    .unwrap();

    for status in [
        forge_credential_status(&daemon, GITHUB).await,
        crate::pr_poller::credential_status(&daemon).await,
        PrSync::new(Arc::new(NoForge), vault.clone())
            .credential_status()
            .await,
    ] {
        let ForgeCredentialStatus::VaultError(message) = status else {
            panic!("expected VaultError, got {status:?}");
        };
        assert!(!message.contains(BACKEND_DETAIL), "{message}");
    }

    let sync = PrSync::new(Arc::new(NoForge), vault);
    assert!(sync.token().await.is_none());

    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("forge credential unavailable: vault read failed"),
        "{logs}"
    );
    assert!(!logs.contains(BACKEND_DETAIL), "{logs}");
}

#[tokio::test]
async fn provisioning_writes_one_versioned_record() {
    let scratch = Scratch::new("one-record");
    let vault = Arc::new(MemoryVault::new());
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(scratch.0.join("state")).with_credentials(CredentialConfig {
            vault: Some(vault.clone()),
            ..Default::default()
        }),
    )
    .unwrap();
    let path = scratch.token_file(&format!("{TOKEN}\n"));
    crate::pr_poller::provision_token(&daemon, &SecretRef::File(path.clone()))
        .await
        .unwrap();
    let stored = vault.get(&token_key(GITHUB)).await.unwrap().unwrap();
    assert_eq!(
        &stored[..],
        vault_record(&format!("file:{path}"), TOKEN).as_bytes()
    );
}
