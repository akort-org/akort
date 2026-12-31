//! The state lock, the snapshot published under it, and the calls that must not wait for it.
//!
//! A call queues its operation in `Intake`, then applies the queue itself if the state lock is free.
//! If the lock is taken, whoever holds it applies the queue after unlocking. No operation is left behind:
//! every unlock is followed by a look at the queue, and queueing and looking both take the `intake` mutex.
//! If the holder looks after the push, it finds the operation. If it looked before, its unlock happened
//! before the caller's `try_lock`, so that `try_lock` can only fail against a later holder, which still has to look.
//!
//! Lock order: `state`, then the pins, then `intake`, then `published`; `state`, then the uplink.

use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use parking_lot::{Mutex, MutexGuard, RwLock};
use tokio::sync::watch;

use super::history::OlderCall;
use super::hot_tail::{PinCounts, PinnedThreads};
use super::stream::Uplink;
use super::transcript_tail::whole_thread;
use super::{State, StoreSnapshot};
use crate::sync::{InterestPhase, InterestSpec, InterestStatus};
use crate::transcripts::ReadId;
use crate::v1;

#[cfg(test)]
pub(super) mod tests;

/// A change a caller asks for without waiting; applied in call order.
#[derive(Debug)]
pub(super) enum Operation {
    OpenInterest(InterestSpec),
    /// Opens the interest only if it is failed or missing when this is applied.
    ReopenFailed(InterestSpec),
    CloseInterest(String),
    SetDraft {
        thread_id: String,
        text: String,
    },
    BeginOlder(OlderCall),
    EndOlder {
        thread_id: String,
        load: ReadId,
    },
    /// The last pin of this thread is gone.
    Unpin(String),
    Prefetch(String),
}

/// What applying an operation did.
struct Applied {
    frame: Option<v1::ClientFrame>,
    /// `false` when a snapshot would show nothing new, so that a refused call wakes no observer.
    is_visible: bool,
}

impl Operation {
    fn apply(&self, state: &mut State) -> Applied {
        let mut frame = None;
        let mut is_visible = true;
        match self {
            Self::OpenInterest(spec) => frame = Some(open_interest(state, spec)),
            Self::ReopenFailed(spec) => {
                is_visible = has_stopped(&state.table.statuses(), &spec.interest_id);
                frame = is_visible.then(|| open_interest(state, spec));
            }
            Self::CloseInterest(id) => {
                let left = shown_thread(state, id);
                frame = state.table.close(id);
                state.forget_lists_of(id);
                state.cursors.forget(id);
                left.into_iter().for_each(|id| state.leave_thread(&id));
                state.follow_feeds();
            }
            Self::SetDraft { thread_id, text } => set_draft(&mut state.view, thread_id, text),
            Self::BeginOlder(call) => is_visible = call.begin(state),
            Self::EndOlder { thread_id, load } => is_visible = state.end_older(thread_id, *load),
            Self::Unpin(thread_id) => {
                state.tails.visit(thread_id);
                is_visible = state.view.transcript.thread(thread_id).is_some();
            }
            Self::Prefetch(thread_id) => {
                state.prefetch.hover(thread_id);
                is_visible = false;
            }
        }
        Applied { frame, is_visible }
    }

    /// Shows this operation in a copy of the published view, with the lowest generation it can get.
    fn preview(&self, view: &mut StoreSnapshot, closed_generation: &mut u64) {
        match self {
            Self::OpenInterest(spec) => preview_open(view, spec, *closed_generation),
            Self::ReopenFailed(spec) => {
                if has_stopped(&view.interests, &spec.interest_id) {
                    preview_open(view, spec, *closed_generation);
                }
            }
            Self::CloseInterest(id) => {
                if let Ok(at) = find_interest(&view.interests, id) {
                    let closed = Arc::make_mut(&mut view.interests).remove(at);
                    *closed_generation = (*closed_generation).max(closed.generation);
                }
            }
            Self::SetDraft { thread_id, text } => set_draft(view, thread_id, text),
            Self::BeginOlder(call) => {
                let begun = view.begin_older(&call.thread_id, call.load);
                tracing::trace!(thread_id = %call.thread_id, ?begun, "load of older messages waits for the state");
            }
            Self::EndOlder { thread_id, load } => {
                view.end_older(thread_id, *load);
            }
            Self::Unpin(_) | Self::Prefetch(_) => {}
        }
    }
}

fn find_interest(interests: &[InterestStatus], id: &str) -> Result<usize, usize> {
    interests.binary_search_by(|known| known.interest_id.as_str().cmp(id))
}

/// Whether nothing loads this interest any more: it failed for good, or it is not open.
fn has_stopped(interests: &[InterestStatus], id: &str) -> bool {
    find_interest(interests, id).map_or(true, |at| {
        matches!(interests[at].phase, InterestPhase::Failed(_))
    })
}

fn open_interest(state: &mut State, spec: &InterestSpec) -> v1::ClientFrame {
    let left = shown_thread(state, &spec.interest_id);
    state.cursors.forget(&spec.interest_id);
    let frame = state.table.subscribe(spec.clone());
    left.into_iter().for_each(|id| state.leave_thread(&id));
    state.enter_thread(spec);
    state.follow_feeds();
    frame
}

fn preview_open(view: &mut StoreSnapshot, spec: &InterestSpec, closed_generation: u64) {
    let mut opened = InterestStatus {
        interest_id: spec.interest_id.clone(),
        generation: closed_generation + 1,
        phase: InterestPhase::Subscribing,
        applied_cursor: None,
        caught_up: false,
    };
    let interests = Arc::make_mut(&mut view.interests);
    match find_interest(interests, &spec.interest_id) {
        Ok(at) => {
            opened.generation = interests[at].generation + 1;
            interests[at] = opened;
        }
        Err(at) => interests.insert(at, opened),
    }
}

fn shown_thread(state: &State, interest_id: &str) -> Option<String> {
    let spec = state.table.spec(interest_id)?;
    whole_thread(spec).map(str::to_owned)
}

fn set_draft(view: &mut StoreSnapshot, thread_id: &str, text: &str) {
    let drafts = Arc::make_mut(&mut view.drafts);
    if text.is_empty() {
        drafts.remove(thread_id);
    } else {
        drafts.insert(thread_id.to_owned(), text.to_owned());
    }
}

#[derive(Default)]
struct Intake {
    /// Operations that are not in the published snapshot yet, oldest first.
    waiting: VecDeque<Arc<Operation>>,
    /// Highest generation of any closed interest, as `InterestTable` counts it.
    closed_generation: u64,
}

pub(super) struct StateCell {
    state: Mutex<State>,
    intake: Mutex<Intake>,
    published: RwLock<Arc<StoreSnapshot>>,
    revision: watch::Sender<u64>,
    uplink: Arc<Uplink>,
    pins: Arc<PinnedThreads>,
}

impl StateCell {
    pub(super) fn new(state: State, uplink: Arc<Uplink>, pins: Arc<PinnedThreads>) -> Self {
        Self {
            published: RwLock::new(Arc::new(state.view.clone())),
            revision: watch::Sender::new(state.view.revision),
            state: Mutex::new(state),
            intake: Mutex::default(),
            uplink,
            pins,
        }
    }

    pub(super) fn lock(&self) -> StateGuard<'_> {
        StateGuard {
            held: Held::new(self.state.lock()),
            after: AfterUnlock {
                cell: self,
                has_frames: false,
            },
        }
    }

    /// Applies `operation` now if the state is free, else leaves it to the holder; never waits for the state.
    pub(super) fn submit(&self, operation: Operation) {
        self.intake.lock().waiting.push_back(Arc::new(operation));
        self.apply_waiting();
    }

    /// The published snapshot, plus the operations still waiting: a caller always reads its own writes.
    pub(super) fn snapshot(&self) -> Arc<StoreSnapshot> {
        let (published, waiting, mut closed_generation) = {
            let intake = self.intake.lock();
            let published = self.published.read().clone();
            if intake.waiting.is_empty() {
                return published;
            }
            let waiting: Vec<_> = intake.waiting.iter().cloned().collect();
            (published, waiting, intake.closed_generation)
        };
        let mut view = StoreSnapshot::clone(&published);
        for operation in waiting {
            operation.preview(&mut view, &mut closed_generation);
        }
        Arc::new(view)
    }

    pub(super) fn revisions(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    fn apply_waiting(&self) {
        // Every pass that took the state lock comes back here, so each unlock is followed by a look.
        while !self.intake.lock().waiting.is_empty() {
            let Some(state) = self.state.try_lock() else {
                return;
            };
            let mut held = Held::new(state);
            // Stay queued until published, so `snapshot` never misses them.
            let operations: Vec<_> = self.intake.lock().waiting.iter().cloned().collect();
            if operations.is_empty() {
                continue;
            }
            let mut is_visible = false;
            for operation in &operations {
                if let Operation::CloseInterest(id) = &**operation {
                    let closed = held.state.table.generation(id).unwrap_or(0);
                    let mut intake = self.intake.lock();
                    intake.closed_generation = intake.closed_generation.max(closed);
                }
                let applied = operation.apply(&mut held.state);
                is_visible |= applied.is_visible;
                if let Some(frame) = applied.frame {
                    self.uplink.queue(frame);
                }
            }
            if is_visible {
                self.publish(&mut held, operations.len(), self.pins.lock());
            } else {
                self.intake.lock().waiting.drain(..operations.len());
            }
            drop(held);
            self.uplink.flush();
        }
    }

    /// Publishes the view, which holds the `applied` oldest waiting operations; under the state lock revisions only grow.
    ///
    /// The pins are held until the snapshot is out: a thread pinned later has lost its rows visibly, one pinned before keeps them.
    fn publish(&self, held: &mut Held<'_>, applied: usize, pins: MutexGuard<'_, PinCounts>) {
        let state = &mut *held.state;
        state.settle_tails(&pins);
        state.view.revision += 1;
        state.view.interests = Arc::new(state.table.statuses());
        let snapshot = Arc::new(state.view.clone());
        let revision = snapshot.revision;
        let (replaced, _applied) = {
            let mut intake = self.intake.lock();
            let replaced = std::mem::replace(&mut *self.published.write(), snapshot);
            let applied: Vec<_> = intake.waiting.drain(..applied).collect();
            (replaced, applied)
        };
        drop(pins);
        held.retired.push(replaced);
        self.revision.send_replace(revision);
    }
}

/// Fields drop in this order: the state is unlocked before a replaced snapshot is freed.
struct Held<'a> {
    state: MutexGuard<'a, State>,
    retired: Vec<Arc<StoreSnapshot>>,
}

impl<'a> Held<'a> {
    fn new(state: MutexGuard<'a, State>) -> Self {
        Self {
            state,
            retired: Vec::new(),
        }
    }
}

/// Sends the frames made under the lock, then applies what was queued meanwhile.
struct AfterUnlock<'a> {
    cell: &'a StateCell,
    has_frames: bool,
}

impl Drop for AfterUnlock<'_> {
    fn drop(&mut self) {
        if self.has_frames {
            self.cell.uplink.flush();
        }
        self.cell.apply_waiting();
    }
}

/// Exclusive access to the state; `after` is the last field because it runs once the state is unlocked.
pub(super) struct StateGuard<'a> {
    held: Held<'a>,
    after: AfterUnlock<'a>,
}

impl StateGuard<'_> {
    pub(super) fn publish(&mut self) {
        let cell = self.after.cell;
        self.publish_with(cell.pins.lock());
    }

    /// `publish` for a caller that decided something by the pins and has held them since.
    pub(super) fn publish_with(&mut self, pins: MutexGuard<'_, PinCounts>) {
        self.after.cell.publish(&mut self.held, 0, pins);
    }

    /// Queues a frame in the order the state produced it; it leaves once the state is unlocked.
    pub(super) fn send(&mut self, frame: v1::ClientFrame) {
        self.after.cell.uplink.queue(frame);
        self.after.has_frames = true;
    }
}

impl Deref for StateGuard<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.held.state
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.held.state
    }
}
