//! S9 host secret storage (C1): memory and keyring vaults with confirmed delete.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use zeroize::Zeroizing;

use super::SecretVault;
use crate::Io;
use crate::error::DaemonError;

/// Process-local vault for tests and hosts that opt into ephemeral credentials.
#[derive(Debug, Default)]
pub struct MemoryVault {
    secrets: Mutex<HashMap<String, Zeroizing<Vec<u8>>>>,
}

impl MemoryVault {
    pub fn new() -> Self {
        Self::default()
    }

    fn secrets(&self) -> std::sync::MutexGuard<'_, HashMap<String, Zeroizing<Vec<u8>>>> {
        self.secrets.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl SecretVault for MemoryVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.secrets()
                .insert(key.to_owned(), Zeroizing::new(secret.to_vec()));
            Ok(())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async move { Ok(self.secrets().get(key).cloned()) })
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.secrets().remove(key);
            Ok(())
        })
    }
}

/// Counts vault operations that are executing right now; closed once at shutdown.
///
/// A ticket is taken by the code that performs the operation itself (inside the blocking
/// closure for the keyring, within one poll for in-memory vaults), so `close_and_wait` only ever
/// waits on work that is already running and never on a task that needs a runtime thread.
#[derive(Debug, Default)]
pub struct VaultGate {
    state: Mutex<(bool, usize)>,
    idle: std::sync::Condvar,
    closing: tokio::sync::Notify,
}

impl VaultGate {
    pub fn enter(self: &Arc<Self>) -> Result<VaultTicket, DaemonError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.0 {
            return Err(DaemonError::VaultUnavailable(
                "daemon is shutting down".into(),
            ));
        }
        state.1 += 1;
        Ok(VaultTicket(self.clone()))
    }

    /// Resolves once shutdown has closed the gate (new operations are refused from then on).
    pub async fn closed(&self) {
        if self.state.lock().unwrap_or_else(|p| p.into_inner()).0 {
            return;
        }
        self.closing.notified().await;
    }

    /// Refuses new operations, then returns once the running ones have finished.
    pub fn close_and_wait(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.0 = true;
        self.closing.notify_one();
        while state.1 > 0 {
            state = self.idle.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }
}

#[derive(Debug)]
pub struct VaultTicket(Arc<VaultGate>);

impl Drop for VaultTicket {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.1 -= 1;
        if state.1 == 0 {
            self.0.idle.notify_all();
        }
    }
}

/// OS keyring-backed vault; `get` after a confirmed `delete` returns `None`.
#[derive(Debug, Clone)]
pub struct KeyringVault {
    pub service: String,
    gate: Arc<VaultGate>,
}

impl KeyringVault {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            gate: Arc::default(),
        }
    }

    /// The gate this vault's blocking operations hold tickets on (drained at shutdown).
    pub fn gate(&self) -> Arc<VaultGate> {
        self.gate.clone()
    }

    /// Runs one blocking keyring operation off the runtime workers (D-Bus round trips block).
    #[cfg(target_os = "linux")]
    async fn blocking<T: Send + 'static>(
        &self,
        key: &str,
        op: impl FnOnce(&keyring::Entry) -> Result<T, keyring::Error> + Send + 'static,
    ) -> Result<T, DaemonError> {
        let service = self.service.clone();
        let key = key.to_owned();
        let gate = self.gate.clone();
        let task = tokio::task::spawn_blocking(move || {
            // The one blocking job that touches the keyring holds the shutdown ticket.
            let _ticket = gate.enter()?;
            let entry = keyring::Entry::new(&service, &key).map_err(unavailable)?;
            op(&entry).map_err(unavailable)
        });
        // Awaited to completion: callers run under the account lock in a detached task, so a
        // deadline here would only let a still-running write outlive the lock.
        task.await
            .map_err(|join| DaemonError::VaultUnavailable(format!("keyring task failed: {join}")))?
    }
}

#[cfg(target_os = "linux")]
fn unavailable(error: keyring::Error) -> DaemonError {
    DaemonError::VaultUnavailable(format!("keyring: {error}"))
}

#[cfg(target_os = "linux")]
fn absent_is_none<T>(result: Result<T, keyring::Error>) -> Result<Option<T>, keyring::Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
impl SecretVault for KeyringVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        let secret = Zeroizing::new(secret.to_vec());
        Box::pin(self.blocking(key, move |entry| entry.set_secret(&secret)))
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(self.blocking(key, |entry| {
            absent_is_none(entry.get_secret()).map(|found| found.map(Zeroizing::new))
        }))
    }

    /// Deletes, then confirms a fresh lookup finds nothing (S9 purge needs a confirmed delete).
    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.blocking(key, |entry| absent_is_none(entry.delete_credential()))
                .await?;
            match self.get(key).await? {
                None => Ok(()),
                Some(_) => Err(DaemonError::VaultUnavailable(
                    "keyring delete was not confirmed".into(),
                )),
            }
        })
    }
}

#[cfg(not(target_os = "linux"))]
impl SecretVault for KeyringVault {
    fn put<'a>(&'a self, _key: &'a str, _secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async {
            Err(DaemonError::VaultUnavailable(
                "OS keyring vault requires Linux".into(),
            ))
        })
    }
    fn get<'a>(&'a self, _key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async {
            Err(DaemonError::VaultUnavailable(
                "OS keyring vault requires Linux".into(),
            ))
        })
    }
    fn delete<'a>(&'a self, _key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async {
            Err(DaemonError::VaultUnavailable(
                "OS keyring vault requires Linux".into(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_vault_confirmed_delete() {
        let vault = MemoryVault::new();
        vault.put("k", b"secret").await.unwrap();
        assert_eq!(&**vault.get("k").await.unwrap().unwrap(), b"secret");
        vault.delete("k").await.unwrap();
        assert!(vault.get("k").await.unwrap().is_none());
        vault.delete("k").await.unwrap();
    }

    /// Writes to the host's real keyring: opt in with `AKORT_TEST_REAL_KEYRING=1`. Every call is
    /// bounded, and a stuck blocking job is abandoned with the runtime, so a Secret Service
    /// prompt or a locked collection fails the test instead of hanging the suite.
    #[test]
    #[ignore = "touches the host keyring; set AKORT_TEST_REAL_KEYRING=1"]
    fn keyring_vault_confirmed_delete_when_available() {
        if std::env::var("AKORT_TEST_REAL_KEYRING").as_deref() != Ok("1") {
            eprintln!("skipped: set AKORT_TEST_REAL_KEYRING=1 to exercise the real keyring");
            return;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let outcome = runtime.block_on(async {
            let bounded = |what: &'static str| {
                move |elapsed: tokio::time::error::Elapsed| {
                    format!("keyring unavailable/locked: {what} timed out ({elapsed})")
                }
            };
            let limit = std::time::Duration::from_secs(10);
            let vault = KeyringVault::new("akort-test-vault");
            let key = format!("probe-{}", std::process::id());
            tokio::time::timeout(limit, vault.put(&key, b"secret"))
                .await
                .map_err(bounded("put"))?
                .map_err(|error| format!("keyring unavailable/locked: {error}"))?;
            let stored = tokio::time::timeout(limit, vault.get(&key))
                .await
                .map_err(bounded("get"))?
                .map_err(|error| format!("keyring unavailable/locked: {error}"))?;
            assert_eq!(
                stored.as_deref().map(|s| s.as_slice()),
                Some(&b"secret"[..])
            );
            tokio::time::timeout(limit, vault.delete(&key))
                .await
                .map_err(bounded("delete"))?
                .map_err(|error| format!("keyring unavailable/locked: {error}"))?;
            let gone = tokio::time::timeout(limit, vault.get(&key))
                .await
                .map_err(bounded("confirm"))?
                .map_err(|error| format!("keyring unavailable/locked: {error}"))?;
            assert!(gone.is_none());
            Ok::<(), String>(())
        });
        // Never wait on a blocking keyring job that is stuck behind a prompt.
        runtime.shutdown_background();
        if let Err(why) = outcome {
            panic!("{why}");
        }
    }
}
