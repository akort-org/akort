//! A state and home folder on disk, and a proxy that lists what a test shows it.

#[cfg(unix)]
use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

#[cfg(unix)]
use super::{AccountError, AccountPool, Binding, HomePin, NewAccount};
#[cfg(unix)]
use crate::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};

#[doc(hidden)]
pub const PROXY: &str = "https://proxy.test";

/// Shows each listed auth_index with its disabled flag, at every base.
#[cfg(unix)]
#[derive(Default)]
#[doc(hidden)]
pub struct Shown(pub Mutex<HashMap<String, bool>>);

#[cfg(unix)]
impl ProxyReader for Shown {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> crate::Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let files = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(auth_index, disabled)| AuthFile {
                auth_index: auth_index.clone(),
                provider: "claude".into(),
                email: None,
                label: None,
                status: None,
                disabled: *disabled,
                quota: None,
                cooldowns: Vec::new(),
            })
            .collect();
        Box::pin(async move { Ok(files) })
    }
}

#[doc(hidden)]
pub struct Dir(pub PathBuf);

impl Dir {
    #[doc(hidden)]
    pub fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = std::env::temp_dir().join(format!("akort-accounts-{id}"));
        for path in ["state", "home/.claude", "home/.codex"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        Self(root.canonicalize().unwrap())
    }

    #[cfg(unix)]
    #[doc(hidden)]
    pub fn pool(&self, reader: Arc<dyn ProxyReader>) -> AccountPool {
        AccountPool::new(&self.0.join("state"), Some(&self.0.join("home")), reader).unwrap()
    }

    #[doc(hidden)]
    pub fn db(&self) -> Connection {
        let mut conn = Connection::open(self.0.join("state").join("accounts-test.sqlite")).unwrap();
        crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        conn
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[doc(hidden)]
pub fn local(pool: &AccountPool, id: &str) -> NewAccount {
    NewAccount {
        account_id: id.into(),
        provider: "claude".into(),
        provider_account_id: format!("org-{id}"),
        priority: 0,
        binding: Binding::Local {
            home_path: pool.prepare_local_home("claude", id).unwrap(),
        },
    }
}

/// Inserts `account` enabled or not, without the checks of a registration.
#[cfg(unix)]
#[doc(hidden)]
pub fn insert(
    sql: &Connection,
    account: &NewAccount,
    binding: &Binding,
    pin: Option<&HomePin>,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    super::insert(sql, account, binding, pin, enabled, now_ms)
}
