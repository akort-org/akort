//! Device storage that a test can hold up or make fail, and the order of what reached it.

use std::sync::Arc;

use akort_client::{
    ClientError, DeviceScope, DeviceStorage, DraftOp, LocalBatch, LocalState, MemoryDeviceStorage,
    Rpc,
};
use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};

use crate::common::{scope, within};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Write {
    Intent,
    Cursors,
    Cleanup,
    Draft,
    BeginSend,
    EndSend,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// An intent became durable.
    Recorded(String),
    /// Cursors became durable, as `(interest, cursor)`.
    Saved(Vec<(String, u64)>),
    Cleaned(String),
    /// Drafts of these threads became durable.
    DraftsSaved(Vec<String>),
    /// A message left its composer, or ended unsent.
    SendBegun(String),
    SendEnded(String),
    Refused(Write),
    /// The host received the command.
    Dispatched(String),
}

struct Hold {
    write: Write,
    started: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

struct Shared {
    memory: MemoryDeviceStorage,
    steps: watch::Sender<Vec<Step>>,
    holds: Mutex<Vec<Hold>>,
    refusals: Mutex<Vec<Write>>,
}

#[derive(Clone)]
pub struct TestStorage(Arc<Shared>);

impl TestStorage {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            memory: MemoryDeviceStorage::new(),
            steps: watch::Sender::new(Vec::new()),
            holds: Mutex::default(),
            refusals: Mutex::default(),
        }))
    }

    /// Stops the next such write before it is durable: resolves once it started, continues when told to.
    pub fn hold_next(&self, write: Write) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let ((started, on_start), (go, release)) = (oneshot::channel(), oneshot::channel());
        self.0.holds.lock().push(Hold {
            write,
            started,
            release,
        });
        (on_start, go)
    }

    pub fn refuse_next(&self, write: Write) {
        self.0.refusals.lock().push(write);
    }

    pub fn log(&self, step: Step) {
        self.0.steps.send_modify(|steps| steps.push(step));
    }

    pub fn steps(&self) -> Vec<Step> {
        self.0.steps.borrow().clone()
    }

    pub async fn wait_for(&self, pred: impl Fn(&[Step]) -> bool) -> Vec<Step> {
        let mut steps = self.0.steps.subscribe();
        within(steps.wait_for(|steps| pred(steps)))
            .await
            .expect("storage outlives the test")
            .clone()
    }

    /// Every cursor commit so far, oldest first.
    pub fn saved(&self) -> Vec<Vec<(String, u64)>> {
        let steps = self.steps().into_iter();
        steps
            .filter_map(|step| match step {
                Step::Saved(cursors) => Some(cursors),
                _ => None,
            })
            .collect()
    }

    pub fn state(&self) -> LocalState {
        self.0.memory.state(&scope())
    }
}

/// The store writes saves together, but every send on its own.
fn draft_step(first: &DraftOp, ops: &[DraftOp]) -> (Write, Step) {
    match first {
        DraftOp::BeginSend { message, .. } => (
            Write::BeginSend,
            Step::SendBegun(message.request_id.clone()),
        ),
        DraftOp::EndSend { request_id, .. } => {
            (Write::EndSend, Step::SendEnded(request_id.clone()))
        }
        DraftOp::Save { .. } => {
            let threads = ops.iter().filter_map(|op| match op {
                DraftOp::Save { thread_id, .. } => Some(thread_id.clone()),
                _ => None,
            });
            (Write::Draft, Step::DraftsSaved(threads.collect()))
        }
    }
}

impl DeviceStorage for TestStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.0.memory.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let (write, step) = if let Some(intent) = batch.put_intents.first() {
            let id = intent.client_request_id.clone();
            (Write::Intent, Step::Recorded(id))
        } else if let Some(id) = batch.remove_intents.first() {
            (Write::Cleanup, Step::Cleaned(id.clone()))
        } else if let Some(op) = batch.draft_ops.first() {
            draft_step(op, &batch.draft_ops)
        } else {
            let cursors = batch.put_cursors.iter();
            let cursors = cursors.map(|c| (c.interest_id.clone(), c.cursor));
            (Write::Cursors, Step::Saved(cursors.collect()))
        };
        let storage = self.clone();
        let hold = {
            let mut holds = self.0.holds.lock();
            let next = holds.iter().position(|hold| hold.write == write);
            next.map(|next| holds.remove(next))
        };
        let is_refused = {
            let mut refusals = self.0.refusals.lock();
            let next = refusals.iter().position(|refused| *refused == write);
            next.map(|next| refusals.remove(next)).is_some()
        };
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.started.send(()).ok();
                hold.release.await.ok();
            }
            if is_refused {
                storage.log(Step::Refused(write));
                return Err(ClientError::DeviceStorage("disk full".into()));
            }
            storage.0.memory.commit(batch).await?;
            storage.log(step);
            Ok(())
        })
    }
}
