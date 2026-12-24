use std::collections::HashMap;
use std::sync::Mutex;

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
