//! In-memory fakes for the mesh secret vault and token endpoint.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use akort_daemon::Io;
use akort_daemon::error::DaemonError;
use akort_daemon::mesh::{SecretVault, TokenEndpoint, TokenEndpointError, TokenGrant};
use parking_lot::Mutex;
use zeroize::Zeroizing;

pub use akort_daemon::mesh::clock::FakeBootClock;

/// In-memory vault with confirmed delete: `get` after `delete` is `None`.
#[derive(Default)]
pub struct MemoryVault {
    secrets: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryVault {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn contains(&self, key: &str) -> bool {
        self.secrets.lock().contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.secrets.lock().len()
    }
}

impl SecretVault for MemoryVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.secrets.lock().insert(key.to_owned(), secret.to_vec());
            Ok(())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async move { Ok(self.secrets.lock().get(key).cloned().map(Zeroizing::new)) })
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.secrets.lock().remove(key);
            Ok(())
        })
    }
}

/// Scripted token endpoint: each `refresh` pops the next queued outcome and records the call.
#[derive(Default)]
pub struct FakeTokenEndpoint {
    script: Mutex<VecDeque<Result<TokenGrant, TokenEndpointError>>>,
    calls: Mutex<Vec<(String, Vec<u8>)>>,
}

impl FakeTokenEndpoint {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn grant(&self, access: &str, refresh: Option<&str>, expires_at_ms: i64) {
        self.script.lock().push_back(Ok(TokenGrant {
            access_token: Zeroizing::new(access.as_bytes().to_vec()),
            refresh_token: refresh.map(|token| Zeroizing::new(token.as_bytes().to_vec())),
            expires_at_ms,
        }));
    }

    pub fn reject(&self) {
        self.script
            .lock()
            .push_back(Err(TokenEndpointError::InvalidGrant));
    }

    pub fn unavailable(&self, why: &str) {
        self.script
            .lock()
            .push_back(Err(TokenEndpointError::Unavailable(why.to_owned())));
    }

    pub fn calls(&self) -> Vec<(String, Vec<u8>)> {
        self.calls.lock().clone()
    }
}

impl TokenEndpoint for FakeTokenEndpoint {
    fn refresh<'a>(
        &'a self,
        account_key: &'a str,
        refresh_token: &'a [u8],
    ) -> Io<'a, Result<TokenGrant, TokenEndpointError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .push((account_key.to_owned(), refresh_token.to_vec()));
            self.script.lock().pop_front().unwrap_or_else(|| {
                Err(TokenEndpointError::Unavailable(
                    "no scripted response".into(),
                ))
            })
        })
    }
}
