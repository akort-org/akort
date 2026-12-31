//! Saves composer drafts in batches, always with the newest content, and tries again when device storage refuses.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::watch;

use super::{Inner, StoredDrafts};
use crate::ClientError;
use crate::outbox::{DraftContent, DraftOp, LocalBatch};

/// How long changes collect before one commit saves them all.
const FLUSH_WINDOW: Duration = Duration::from_secs(1);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(30);
/// Failures in a row after which the owner is told.
const FAILURES_BEFORE_NOTICE: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct WaitingDraft {
    seq: u64,
    content: Option<DraftContent>,
}

/// The newest draft of each thread that device storage does not have yet.
#[derive(Debug, Default)]
struct DraftLedger {
    waiting: BTreeMap<String, WaitingDraft>,
    writing: BTreeMap<String, WaitingDraft>,
    /// Threads with a message on its way out of or back into the composer; no save of theirs is started.
    held: BTreeMap<String, usize>,
    failures: u32,
}

impl DraftLedger {
    fn note(&mut self, thread_id: &str, draft: WaitingDraft) {
        let known = self.waiting.get(thread_id);
        if known.is_none_or(|known| known.seq < draft.seq) {
            self.waiting.insert(thread_id.to_owned(), draft);
        }
    }

    fn has_work(&self) -> bool {
        let mut waiting = self.waiting.keys().chain(self.writing.keys());
        waiting.any(|id| !self.held.contains_key(id))
    }

    fn begin_write(&mut self) -> Vec<DraftOp> {
        // Drafts still here belong to a write that was abandoned halfway.
        self.requeue_writing();
        let held = &self.held;
        self.writing = self
            .waiting
            .extract_if(.., |id, _| !held.contains_key(id))
            .collect();
        let writing = self.writing.iter();
        writing
            .map(|(thread_id, draft)| DraftOp::Save {
                thread_id: thread_id.clone(),
                seq: draft.seq,
                content: draft.content.clone(),
            })
            .collect()
    }

    fn requeue_writing(&mut self) {
        for (thread_id, draft) in std::mem::take(&mut self.writing) {
            self.note(&thread_id, draft);
        }
    }

    /// Drops what the composer held before `seq`: device storage would ignore it.
    fn drop_older(&mut self, thread_id: &str, seq: u64) {
        for drafts in [&mut self.waiting, &mut self.writing] {
            if drafts.get(thread_id).is_some_and(|draft| draft.seq < seq) {
                drafts.remove(thread_id);
            }
        }
    }

    fn release(&mut self, thread_id: &str) {
        if let Some(holds) = self.held.get_mut(thread_id) {
            *holds -= 1;
            if *holds == 0 {
                self.held.remove(thread_id);
            }
        }
    }
}

pub(super) struct DraftWrites {
    ledger: Mutex<DraftLedger>,
    /// Held for the whole of a commit of saves, so there is at most one in flight.
    write: tokio::sync::Mutex<()>,
    /// Tells the flusher to look again; it ends when this is dropped.
    wake: watch::Sender<()>,
    is_flusher_running: AtomicBool,
    not_saved: watch::Sender<Option<Arc<str>>>,
    loaded: Mutex<Option<StoredDrafts>>,
}

impl Default for DraftWrites {
    fn default() -> Self {
        Self {
            ledger: Mutex::default(),
            write: tokio::sync::Mutex::default(),
            wake: watch::Sender::new(()),
            is_flusher_running: AtomicBool::new(false),
            not_saved: watch::Sender::new(None),
            loaded: Mutex::default(),
        }
    }
}

impl DraftWrites {
    pub(super) fn note(&self, thread_id: &str, seq: u64, content: Option<DraftContent>) {
        let draft = WaitingDraft { seq, content };
        self.ledger.lock().note(thread_id, draft);
        self.wake.send_replace(());
    }

    /// Why drafts are not being saved, once that is worth telling.
    pub(super) fn not_saved(&self) -> watch::Receiver<Option<Arc<str>>> {
        self.not_saved.subscribe()
    }

    pub(super) fn set_loaded(&self, stored: StoredDrafts) {
        *self.loaded.lock() = Some(stored);
    }

    pub(super) fn take_loaded(&self) -> Option<StoredDrafts> {
        self.loaded.lock().take()
    }

    fn finish_write(&self, written: &Result<(), ClientError>) {
        let mut ledger = self.ledger.lock();
        let reason = match written {
            Ok(()) => {
                ledger.writing.clear();
                ledger.failures = 0;
                None
            }
            Err(error) => {
                ledger.requeue_writing();
                ledger.failures = ledger.failures.saturating_add(1);
                let failures = ledger.failures;
                tracing::warn!(
                    code = "drafts_not_saved",
                    %error,
                    failures,
                    "drafts not saved; kept to try again"
                );
                if failures < FAILURES_BEFORE_NOTICE {
                    return;
                }
                Some(Arc::from(error.to_string()))
            }
        };
        self.not_saved.send_if_modified(|shown| {
            let is_new = *shown != reason;
            *shown = reason;
            is_new
        });
    }
}

/// Keeps the saves of one thread back while a message leaves or re-enters its composer; dropping it lets them go on.
pub(super) struct DraftHold {
    inner: Arc<Inner>,
    thread_id: String,
}

impl DraftHold {
    pub(super) fn new(inner: Arc<Inner>, thread_id: &str) -> Self {
        let thread_id = thread_id.to_owned();
        let mut ledger = inner.drafts.ledger.lock();
        *ledger.held.entry(thread_id.clone()).or_default() += 1;
        drop(ledger);
        Self { inner, thread_id }
    }

    /// Writes `op` at once: it never waits for a save in flight, which the sequence number of `op` shuts out.
    pub(super) async fn write(self, op: DraftOp) -> Result<(), ClientError> {
        let replaced = match &op {
            DraftOp::Save { seq, .. } | DraftOp::BeginSend { seq, .. } => Some(*seq),
            DraftOp::EndSend { seq, draft, .. } => draft.is_some().then_some(*seq),
        };
        let mut batch = LocalBatch::new(self.inner.scope.clone());
        batch.draft_ops.push(op);
        self.inner.storage.commit(batch).await?;
        if let Some(seq) = replaced {
            let mut ledger = self.inner.drafts.ledger.lock();
            ledger.drop_older(&self.thread_id, seq);
        }
        Ok(())
    }
}

impl Drop for DraftHold {
    fn drop(&mut self) {
        let drafts = &self.inner.drafts;
        drafts.ledger.lock().release(&self.thread_id);
        drafts.wake.send_replace(());
    }
}

impl Inner {
    /// Needs a tokio runtime, unlike `note`, which the UI calls from its own thread.
    pub(super) fn ensure_draft_flusher(self: &Arc<Self>) {
        if !self.drafts.is_flusher_running.swap(true, Ordering::Relaxed) {
            let wake = self.drafts.wake.subscribe();
            tokio::spawn(run_flusher(Arc::downgrade(self), wake));
        }
    }

    /// Saves every waiting draft in one commit, except those of threads whose message is moving.
    pub(super) async fn flush_drafts(&self) -> Result<(), ClientError> {
        let _turn = self.drafts.write.lock().await;
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.draft_ops = self.drafts.ledger.lock().begin_write();
        if batch.draft_ops.is_empty() {
            return Ok(());
        }
        let written = self.storage.commit(batch).await;
        self.drafts.finish_write(&written);
        written
    }
}

fn flush_pause(failures: u32) -> Duration {
    FLUSH_WINDOW
        .saturating_mul(1 << failures.min(10))
        .min(MAX_RETRY_PAUSE)
}

async fn run_flusher(store: Weak<Inner>, mut wake: watch::Receiver<()>) {
    loop {
        let Some(pause) = store.upgrade().map(|inner| {
            let ledger = inner.drafts.ledger.lock();
            ledger.has_work().then(|| flush_pause(ledger.failures))
        }) else {
            return;
        };
        let Some(pause) = pause else {
            if wake.changed().await.is_err() {
                return;
            }
            continue;
        };
        tokio::time::sleep(pause).await;
        let Some(inner) = store.upgrade() else {
            return;
        };
        // A failure is logged, counted and shown by `finish_write`; the draft waits for the next round.
        inner.flush_drafts().await.ok();
    }
}

#[cfg(test)]
mod tests;
