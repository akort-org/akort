use std::sync::Arc;

use akort_daemon_kernel::Io;
use akort_daemon_routing::routing::accounts::{
    AccountPool, Binding, SecretScheme, account_secret_ref,
};
use akort_daemon_routing::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};

use super::support::fresh_db;

fn proxy_auth_file(auth_index: &str) -> AuthFile {
    AuthFile {
        auth_index: auth_index.into(),
        provider: "claude".into(),
        email: None,
        label: None,
        status: None,
        disabled: false,
        quota: None,
        cooldowns: Vec::new(),
    }
}

struct EnabledProxyReader;

impl ProxyReader for EnabledProxyReader {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let files = vec![proxy_auth_file("p1"), proxy_auth_file("p2")];
        Box::pin(async move { Ok(files) })
    }
}

#[tokio::test]
async fn disabled_proxy_accounts_with_explicit_ports_are_enabled_again() {
    const URLS: [(&str, &str); 2] = [
        ("p1", "https://proxy.test:443/v1"),
        ("p2", "https://proxy.test.:443/v1"),
    ];
    let (dir, conn) = fresh_db("proxy-account-enable");
    for (id, base_url) in URLS {
        let secret_ref = account_secret_ref(SecretScheme::Keychain, "claude", id);
        conn.execute_batch(&format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('{id}', 'claude', 'org-{id}', 'cliproxy', 0, 0, 'cliproxy', '{base_url}',
                     '{secret_ref}', 1, 1)"
        ))
        .expect("disabled proxy account");
    }
    let pool = AccountPool::new(dir.path(), None, Arc::new(EnabledProxyReader)).expect("pool");
    for (now_ms, (id, expected)) in (10..).zip(URLS) {
        let account = pool.enable(&conn, id, now_ms).await.expect("enable");
        assert!(account.enabled && account.generation == 1, "{id}");
        assert!(
            matches!(account.binding, Binding::Cliproxy { ref base_url, .. } if base_url == expected),
            "{id}"
        );
    }
}
