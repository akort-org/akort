//! The turn each thread is on, read once per transcript change and trusted only while an interest keeps it current.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use akort_client::StoreSnapshot;
use akort_client::v1::AgentState;

use super::super::interest_live_at_least;
use crate::v1;
use crate::views::agent_chat::delivery::ActiveTurn;

type Transcript = BTreeMap<String, v1::TranscriptItem>;

#[cfg(test)]
thread_local! {
    /// Transcript items read while indexing turns.
    pub(crate) static TURN_ITEMS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The latest turn named in each thread; the weak source tells a changed transcript from the indexed one.
#[derive(Default)]
struct TurnIndex {
    source: Weak<Transcript>,
    latest: HashMap<String, String>,
}

impl TurnIndex {
    fn refresh(&mut self, transcript: &Arc<Transcript>) {
        if std::ptr::eq(self.source.as_ptr(), Arc::as_ptr(transcript)) {
            return;
        }
        let mut latest: HashMap<&str, &v1::TranscriptItem> = HashMap::new();
        for item in transcript.values() {
            #[cfg(test)]
            TURN_ITEMS_READ.with(|count| count.set(count.get() + 1));
            // An undelivered system notice names no turn and does not end the running one.
            if item.turn_id.is_empty() {
                continue;
            }
            let entry = latest.entry(&item.thread_id).or_insert(item);
            if item.ordinal >= entry.ordinal {
                *entry = item;
            }
        }
        self.latest = latest
            .into_iter()
            .map(|(thread_id, item)| (thread_id.to_owned(), item.turn_id.clone()))
            .collect();
        self.source = Arc::downgrade(transcript);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Coverage {
    thread_id: String,
    generation: u64,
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
        self.with(|interests| {
            interests.iter().any(|(id, coverage)| {
                coverage.thread_id == thread_id
                    && interest_live_at_least(snapshot, id, coverage.generation)
            })
        })
    }
}

/// One live interest that keeps a thread's transcript current.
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
        let mut index = TurnIndex::default();
        same_state && self.interests.follow(latest, &self.thread_id) && {
            index.refresh(&latest.transcript);
            index.latest.get(&self.thread_id) == Some(&self.turn.turn_id)
        }
    }
}

#[derive(Default)]
pub(in crate::session) struct ThreadTurns {
    index: RefCell<TurnIndex>,
    interests: Interests,
}

impl ThreadTurns {
    pub(in crate::session) fn latest(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Option<String> {
        let mut index = self.index.borrow_mut();
        index.refresh(&snapshot.transcript);
        index.latest.get(thread_id).cloned()
    }

    /// Records that `interest_id`, just opened on the store behind `opened`, follows `thread_id`.
    pub(in crate::session) fn cover(
        &self,
        opened: &StoreSnapshot,
        interest_id: &str,
        thread_id: &str,
    ) {
        let generation = opened.interest(interest_id).map_or(0, |i| i.generation);
        let coverage = Coverage {
            thread_id: thread_id.to_owned(),
            generation,
        };
        self.interests
            .with(|interests| interests.insert(interest_id.to_owned(), coverage));
    }

    pub(in crate::session) fn uncover(&self, interest_id: &str) {
        self.interests
            .with(|interests| interests.remove(interest_id));
    }

    pub(in crate::session) fn is_current(&self, snapshot: &StoreSnapshot, thread_id: &str) -> bool {
        self.interests.follow(snapshot, thread_id)
    }

    pub(super) fn live_interests(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Vec<LiveInterest> {
        self.interests.with(|interests| {
            let covering = interests
                .iter()
                .filter(|(_, coverage)| coverage.thread_id == thread_id);
            covering
                .filter(|(id, c)| interest_live_at_least(snapshot, id, c.generation))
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

    #[cfg(test)]
    pub(super) fn covering(&self, thread_id: &str) -> Vec<String> {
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
