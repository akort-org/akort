use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::client::Rpc;
use crate::store::ActivityMarks;
use crate::v1;

mod drafts;

pub use drafts::{DraftFence, MAX_DRAFT_BYTES};

/// Binds local state to one environment, paired principal and device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceScope {
    pub environment_id: String,
    pub principal_id: String,
    pub device_id: String,
}

/// A pending intent persisted before transmission; `payload` is the prost-encoded request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingIntent {
    pub client_request_id: String,
    pub method: String,
    pub payload: Vec<u8>,
}

/// A durable per-interest applied position on the environment cursor chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedCursor {
    pub interest_id: String,
    pub stream_epoch: String,
    pub cursor: u64,
}

/// What one composer holds: text, quotes and files together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftContent {
    pub text: String,
    pub citations: Vec<v1::MessageCitation>,
    pub attachments: Vec<DraftAttachment>,
    pub edited_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAttachment {
    pub name: String,
    /// `None` if the upload had not finished.
    pub uploaded: Option<v1::Attachment>,
}

/// A message that left its composer, kept until the host has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldMessage {
    pub request_id: String,
    pub thread_id: String,
    pub content: DraftContent,
}

/// `seq` comes from `next_draft_seq`; storage ignores a draft that is not newer than the thread's last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftOp {
    /// `None` removes the draft.
    Save {
        thread_id: String,
        seq: u64,
        content: Option<DraftContent>,
    },
    /// The message leaves the composer: adds it to `sending` and removes the thread's draft.
    BeginSend { seq: u64, message: HeldMessage },
    /// Put back or dismissed: removes it from `sending`, and saves `draft` if there is one.
    EndSend {
        seq: u64,
        thread_id: String,
        request_id: String,
        draft: Option<DraftContent>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalState {
    pub cursors: BTreeMap<String, AppliedCursor>,
    pub intents: BTreeMap<String, PendingIntent>,
    pub setup_skipped: bool,
    pub activity_marks: ActivityMarks,
    /// Set when persisted marks were refused as malformed; not serialized to disk.
    pub activity_marks_refused: Option<String>,
    /// What a caller's own request ids were first used for, by id; kept after the request settles.
    pub identities: BTreeMap<String, String>,
    /// By thread: what the composer holds.
    pub drafts: BTreeMap<String, DraftContent>,
    /// By request: left the composer, not yet in the outbox.
    pub sending: BTreeMap<String, HeldMessage>,
    /// By request: the outbox has it; kept in case the host refuses it.
    pub handed_over: BTreeMap<String, HeldMessage>,
}

/// One atomic local write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBatch {
    pub scope: DeviceScope,
    pub put_cursors: Vec<AppliedCursor>,
    pub put_intents: Vec<PendingIntent>,
    /// An intent removed without a receipt in `settled` was never taken, so its identity goes with it.
    pub remove_intents: Vec<String>,
    /// The host's receipts of removed intents; storage that keeps its own copy of a request settles it in this same write.
    pub settled: Vec<v1::Receipt>,
    /// `(client_request_id, identity)` of recorded intents whose caller may repeat the id.
    pub put_identities: Vec<(String, String)>,
    /// `None` leaves the stored choice as it is.
    pub setup_skipped: Option<bool>,
    /// `None` leaves the stored marks as they are.
    pub activity_marks: Option<ActivityMarks>,
    /// Monotonic save sequence assigned by the caller; `0` applies unconditionally.
    pub activity_marks_seq: u64,
    pub draft_ops: Vec<DraftOp>,
}

impl LocalBatch {
    pub fn new(scope: DeviceScope) -> Self {
        Self {
            scope,
            put_cursors: Vec::new(),
            put_intents: Vec::new(),
            remove_intents: Vec::new(),
            settled: Vec::new(),
            put_identities: Vec::new(),
            setup_skipped: None,
            activity_marks: None,
            activity_marks_seq: 0,
            draft_ops: Vec::new(),
        }
    }
}

/// Device-local durability for applied cursors and the outbox; platforms supply their own.
pub trait DeviceStorage: Send + Sync + 'static {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState>;
    fn commit(&self, batch: LocalBatch) -> Rpc<()>;
}

/// In-process storage for tests, Shadow demos and platforms without persistence.
#[derive(Debug, Default, Clone)]
pub struct MemoryDeviceStorage {
    states: Arc<Mutex<BTreeMap<DeviceScope, LocalState>>>,
    marks_seq: Arc<Mutex<BTreeMap<DeviceScope, u64>>>,
    draft_fences: Arc<Mutex<BTreeMap<DeviceScope, DraftFence>>>,
    commits: Arc<Mutex<u64>>,
}

impl MemoryDeviceStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn commit_count(&self) -> u64 {
        *self.commits.lock()
    }

    pub fn state(&self, scope: &DeviceScope) -> LocalState {
        self.states.lock().get(scope).cloned().unwrap_or_default()
    }
}

impl DeviceStorage for MemoryDeviceStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        let state = self.state(&scope);
        Box::pin(async move { Ok(state) })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        {
            let mut states = self.states.lock();
            let mut seqs = self.marks_seq.lock();
            let mut fences = self.draft_fences.lock();
            let scope = batch.scope.clone();
            let state = states.entry(scope.clone()).or_default();
            let fence = fences.entry(scope.clone()).or_default();
            if let Err(error) = state.move_messages(fence, &batch) {
                return Box::pin(async move { Err(error) });
            }
            for cursor in batch.put_cursors {
                state.cursors.insert(cursor.interest_id.clone(), cursor);
            }
            for intent in batch.put_intents {
                state
                    .intents
                    .insert(intent.client_request_id.clone(), intent);
            }
            state.identities.extend(batch.put_identities);
            for id in batch.remove_intents {
                state.intents.remove(&id);
                if !batch.settled.iter().any(|r| r.client_request_id == id) {
                    state.identities.remove(&id);
                }
            }
            if let Some(skipped) = batch.setup_skipped {
                state.setup_skipped = skipped;
            }
            if let Some(marks) = batch.activity_marks {
                let last = seqs.entry(scope).or_default();
                if batch.activity_marks_seq == 0 || batch.activity_marks_seq >= *last {
                    if batch.activity_marks_seq > *last {
                        *last = batch.activity_marks_seq;
                    }
                    state.activity_marks = marks;
                    state.activity_marks_refused = None;
                }
            }
            *self.commits.lock() += 1;
        }
        Box::pin(async { Ok(()) })
    }
}
