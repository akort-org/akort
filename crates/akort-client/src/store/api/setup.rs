//! Whether this device skipped the first-run setup; kept beside the outbox in device storage.

use parking_lot::Mutex;

use crate::client::Rpc;
use crate::outbox::LocalBatch;
use crate::store::AkortStore;

#[derive(Default)]
pub(in crate::store) struct SetupChoice {
    skipped: Mutex<Option<bool>>,
    /// Held for a whole commit, so the last write to land carries the newest choice.
    write: tokio::sync::Mutex<()>,
}

impl SetupChoice {
    /// Takes the stored value, unless the user already chose while it was being read.
    pub(in crate::store) fn fill(&self, stored: bool) {
        self.skipped.lock().get_or_insert(stored);
    }
}

impl AkortStore {
    /// `None` until this device's local state has been read.
    pub fn setup_skipped(&self) -> Option<bool> {
        *self.inner.setup.skipped.lock()
    }

    /// Reads the stored choice on its own, for a store whose outbox was not restored.
    pub fn load_setup_skipped(&self) -> Rpc<()> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let local = inner.storage.load(inner.scope.clone()).await?;
            inner.setup.fill(local.setup_skipped);
            Ok(())
        })
    }

    /// `setup_skipped` answers with the new choice at once; the returned call makes it durable.
    pub fn set_setup_skipped(&self, skipped: bool) -> Rpc<()> {
        let inner = self.inner.clone();
        *inner.setup.skipped.lock() = Some(skipped);
        Box::pin(async move {
            let _turn = inner.setup.write.lock().await;
            let mut batch = LocalBatch::new(inner.scope.clone());
            batch.setup_skipped = *inner.setup.skipped.lock();
            inner.storage.commit(batch).await
        })
    }
}
