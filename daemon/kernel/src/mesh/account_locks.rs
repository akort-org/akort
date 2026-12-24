use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Serializes refresh, lease issuance and transfer per account (S9; ≤20 accounts).
#[derive(Debug, Default)]
pub struct AccountLocks {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AccountLocks {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn lock(&self, account_key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(account_key.to_owned())
            .or_default()
            .clone();
        lock.lock_owned().await
    }
}
