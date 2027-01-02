//! Composer drafts and messages on their way out, as device storage keeps them across restarts.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::watch;

use crate::ClientError;
use crate::client::Rpc;
use crate::outbox::{DraftContent, DraftOp, HeldMessage};
use crate::store::AkortStore;
use crate::store::draft_flush::DraftHold;

/// Process-wide, so a second store or session never starts again at a low number.
static NEXT_DRAFT_SEQ: AtomicU64 = AtomicU64::new(1);

/// The next generation of a draft; every change of a composer takes a new one.
pub fn next_draft_seq() -> u64 {
    NEXT_DRAFT_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// What the last run left on this device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredDrafts {
    /// By thread: what its composer held.
    pub drafts: BTreeMap<String, DraftContent>,
    /// Messages that were not sent, oldest first.
    pub sending: Vec<HeldMessage>,
    /// Messages whose request is still open, oldest first.
    pub handed_over: Vec<HeldMessage>,
}

impl AkortStore {
    /// Reads the stored drafts and messages; call it after `restore_outbox`, which can still move some.
    pub fn load_drafts(&self) -> Rpc<()> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let local = inner.storage.load(inner.scope.clone()).await?;
            // Request ids are UUIDv7, so their order is the order of sending.
            inner.drafts.set_loaded(StoredDrafts {
                drafts: local.drafts,
                sending: local.sending.into_values().collect(),
                handed_over: local.handed_over.into_values().collect(),
            });
            Ok(())
        })
    }

    /// What `load_drafts` read, once; `None` if it was not called or its result is already taken.
    pub fn take_loaded_drafts(&self) -> Option<StoredDrafts> {
        self.inner.drafts.take_loaded()
    }

    /// Queues the newest content of a composer, saved within a second; an error means it is too long and is not queued.
    pub fn save_draft(
        &self,
        thread_id: &str,
        seq: u64,
        content: Option<DraftContent>,
    ) -> Result<(), ClientError> {
        let content = content.filter(|content| !content.is_empty());
        if thread_id.is_empty() {
            return Err(ClientError::InvalidArgument(
                "a draft needs its thread".into(),
            ));
        }
        if let Some(content) = &content {
            content.check_size()?;
        }
        self.inner.drafts.note(thread_id, seq, content);
        Ok(())
    }

    /// Why drafts are not being saved, after three failures in a row; `None` again after the next success.
    pub fn drafts_not_saved(&self) -> watch::Receiver<Option<Arc<str>>> {
        self.inner.drafts.not_saved()
    }

    /// Saves waiting drafts now; a host that quits awaits it.
    pub fn flush_drafts(&self) -> Rpc<()> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.flush_drafts().await })
    }

    /// Takes the message out of the stored draft; only after `Ok` may the composer be cleared and the message sent.
    pub fn begin_send(&self, message: HeldMessage) -> Rpc<()> {
        // Numbered at the call: whatever is typed while this is written is newer.
        let (seq, thread_id) = (next_draft_seq(), message.thread_id.clone());
        let inner = self.inner.clone();
        let hold = DraftHold::new(inner.clone(), &thread_id);
        Box::pin(async move {
            let kept = Arc::new(message.clone());
            hold.write(DraftOp::BeginSend { seq, message }).await?;
            let mut state = inner.state.lock();
            state.messages.insert(kept.request_id.clone(), kept);
            Ok(())
        })
    }

    /// Ends an unsent message: `draft` is what the composer holds with it put back, `None` dismisses it.
    pub fn end_send(
        &self,
        thread_id: &str,
        request_id: &str,
        draft: Option<DraftContent>,
    ) -> Rpc<()> {
        let inner = self.inner.clone();
        let hold = DraftHold::new(inner.clone(), thread_id);
        let request_id = request_id.to_owned();
        let op = DraftOp::EndSend {
            seq: next_draft_seq(),
            thread_id: thread_id.to_owned(),
            request_id: request_id.clone(),
            draft,
        };
        Box::pin(async move {
            hold.write(op).await?;
            inner.state.lock().messages.remove(&request_id);
            Ok(())
        })
    }
}
