//! The turn each thread is on, trusted only while an interest keeps its transcript current, and the pins those threads hold.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use akort_client::v1::AgentState;
use akort_client::{AkortStore, InterestPhase, StoreSnapshot, ThreadPin};

use super::super::interest_live_at_least;
use crate::composer::delivery::ActiveTurn;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Transcript rows read while looking for turns.
    #[doc(hidden)]
    pub static TURN_ITEMS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The latest turn the loaded rows of `thread_id` name; a row without one does not end the running turn.
fn latest_turn<'a>(snapshot: &'a StoreSnapshot, thread_id: &str) -> Option<&'a str> {
    let read = || snapshot.transcript.thread(thread_id)?.latest_turn_id();
    #[cfg(any(test, feature = "test-support"))]
    {
        let (turn, cost) = akort_client::transcripts::measure(read);
        TURN_ITEMS_READ.with(|count| count.set(count.get() + cost.rows_visited));
        turn
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        read()
    }
}

/// Rows kept from an earlier load can name a turn that is over by now.
pub(super) fn is_stale(snapshot: &StoreSnapshot, thread_id: &str) -> bool {
    let window = snapshot.transcript.thread(thread_id);
    window.is_some_and(|window| window.is_stale())
}

#[derive(Debug, PartialEq, Eq)]
struct Coverage {
    thread_id: String,
    generation: u64,
    /// ID and generation of the queue interest a chat opens beside its transcript; a grid pane has none.
    queue: Option<(String, u64)>,
}

/// Transcript interests by ID; one ID can move to another thread, which raises its generation.
#[derive(Default, Clone)]
struct Interests(Arc<Mutex<HashMap<String, Coverage>>>);

impl Interests {
    fn with<T>(&self, read: impl FnOnce(&mut HashMap<String, Coverage>) -> T) -> T {
        read(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Whether a live interest keeps the transcript of `thread_id` current in `snapshot`.
    fn follow(&self, snapshot: &StoreSnapshot, thread_id: &str) -> bool {
        !is_stale(snapshot, thread_id)
            && self.with(|interests| {
                interests.iter().any(|(id, coverage)| {
                    coverage.thread_id == thread_id
                        && interest_live_at_least(snapshot, id, coverage.generation)
                })
            })
    }
}

/// One live interest in a thread's transcript or queue.
pub(super) struct LiveInterest {
    pub(super) id: String,
    pub(super) generation: u64,
    pub(super) applied: u64,
    pub(super) caught_up: bool,
}

/// The turn a message is meant for, checked against the store itself right before it is sent.
pub(super) struct TurnFence {
    turn: ActiveTurn,
    thread_id: String,
    was_running: bool,
    interests: Interests,
}

impl TurnFence {
    pub(super) fn holds(&self, latest: &StoreSnapshot) -> bool {
        let state = latest
            .agents
            .get(&self.turn.agent_id)
            .and_then(|agent| agent.state)
            .and_then(|raw| AgentState::try_from(raw).ok());
        let same_state = match state {
            Some(AgentState::Running) => self.was_running,
            Some(AgentState::Waiting | AgentState::NeedsYou) => !self.was_running,
            _ => false,
        };
        same_state
            && self.interests.follow(latest, &self.thread_id)
            && latest_turn(latest, &self.thread_id) == Some(self.turn.turn_id.as_str())
    }
}

fn opened_generation(store: &AkortStore, interest_id: &str) -> u64 {
    let opened = store.snapshot();
    opened.interest(interest_id).map_or(0, |i| i.generation)
}

#[derive(Default)]
pub(in crate::session) struct ThreadTurns {
    interests: Interests,
    /// Pins by interest ID, kept apart from `interests`, which a fence can hold past the session.
    pins: RefCell<HashMap<String, ThreadPin>>,
}

impl ThreadTurns {
    pub(in crate::session) fn latest(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Option<String> {
        latest_turn(snapshot, thread_id).map(str::to_owned)
    }

    /// Records that `interest_id`, just opened on `store`, follows `thread_id`, and pins that thread.
    pub(in crate::session) fn cover(&self, store: &AkortStore, interest_id: &str, thread_id: &str) {
        let generation = opened_generation(store, interest_id);
        self.cover_from(store, interest_id, thread_id, generation, None);
    }

    /// `cover` for a chat, which opened `queue_id` for the thread as well.
    pub(in crate::session) fn cover_chat(
        &self,
        store: &AkortStore,
        transcript_id: &str,
        queue_id: &str,
        thread_id: &str,
    ) {
        let generation = opened_generation(store, transcript_id);
        let queue = (queue_id.to_owned(), opened_generation(store, queue_id));
        self.cover_from(store, transcript_id, thread_id, generation, Some(queue));
    }

    /// `cover` for interests whose generations are known.
    pub(super) fn cover_from(
        &self,
        store: &AkortStore,
        interest_id: &str,
        thread_id: &str,
        generation: u64,
        queue: Option<(String, u64)>,
    ) {
        let pin = store.pin_thread(thread_id);
        let replaced = self.pins.borrow_mut().insert(interest_id.to_owned(), pin);
        let coverage = Coverage {
            thread_id: thread_id.to_owned(),
            generation,
            queue,
        };
        self.interests
            .with(|interests| interests.insert(interest_id.to_owned(), coverage));
        drop(replaced);
    }

    pub(in crate::session) fn uncover(&self, interest_id: &str) {
        self.interests
            .with(|interests| interests.remove(interest_id));
        self.pins.borrow_mut().remove(interest_id);
    }

    pub(in crate::session) fn is_current(&self, snapshot: &StoreSnapshot, thread_id: &str) -> bool {
        self.interests.follow(snapshot, thread_id)
    }

    /// Why no interest can load the transcript of `thread_id`; `None` while one of them has it or still tries.
    pub(super) fn load_failure(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Option<Arc<str>> {
        self.interests.with(|interests| {
            let mut failure = None;
            for (id, coverage) in interests {
                if coverage.thread_id != thread_id {
                    continue;
                }
                let status = snapshot.interest(id)?;
                match &status.phase {
                    InterestPhase::Failed(reason) if status.generation >= coverage.generation => {
                        failure = Some(Arc::clone(reason));
                    }
                    _ => return None,
                }
            }
            failure
        })
    }

    /// The live interests in the queue of `thread_id`.
    pub(super) fn live_queues(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Vec<LiveInterest> {
        self.live(snapshot, thread_id, |_, coverage| {
            let (id, generation) = coverage.queue.as_ref()?;
            Some((id, *generation))
        })
    }

    /// The live interests in the transcript of `thread_id`.
    pub(super) fn live_transcripts(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Vec<LiveInterest> {
        self.live(snapshot, thread_id, |id, coverage| {
            Some((id, coverage.generation))
        })
    }

    fn live(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
        pick: impl for<'a> Fn(&'a String, &'a Coverage) -> Option<(&'a String, u64)>,
    ) -> Vec<LiveInterest> {
        self.interests.with(|interests| {
            let covering = interests
                .iter()
                .filter(|(_, coverage)| coverage.thread_id == thread_id);
            covering
                .filter_map(|(id, coverage)| pick(id, coverage))
                .filter(|(id, generation)| interest_live_at_least(snapshot, id, *generation))
                .filter_map(|(id, _)| {
                    let status = snapshot.interest(id)?;
                    Some(LiveInterest {
                        id: id.clone(),
                        generation: status.generation,
                        applied: status.applied_cursor?,
                        caught_up: status.caught_up,
                    })
                })
                .collect()
        })
    }

    pub(super) fn fence(&self, turn: &ActiveTurn, thread_id: &str, was_running: bool) -> TurnFence {
        TurnFence {
            turn: turn.clone(),
            thread_id: thread_id.to_owned(),
            was_running,
            interests: self.interests.clone(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::session) fn covering(&self, thread_id: &str) -> Vec<String> {
        self.interests.with(|interests| {
            let mut ids: Vec<String> = interests
                .iter()
                .filter(|(_, coverage)| coverage.thread_id == thread_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.sort();
            ids
        })
    }
}

#[cfg(test)]
#[path = "turns_tests.rs"]
mod tests;
