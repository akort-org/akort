//! Loads the newest messages of threads before anybody opens them.
//!
//! One worker per started store reads two pages at a time. It runs only while the environment's interest is live,
//! because nothing else would keep what it loads up to date.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Weak};

use tokio::sync::Notify;
use tokio::task::JoinSet;

use super::bounded::rrev;
use super::history::walk::Ask;
use super::hot_tail::PinCounts;
use super::page_reads::PageRead;
use super::state_cell::Operation;
use super::transcript_tail::{TailOrigin, TranscriptTail};
use super::{AkortStore, ConnectionState, Inner, State};
use crate::transcripts::ReadId;
use crate::{ClientError, v1};

const PAGE_ROWS: usize = 50;
const MAX_IN_FLIGHT: usize = 2;
/// Threads one round loads.
const ROUND_THREADS: usize = 16;
/// Threads asked for by hand that may wait; a pointer that sweeps a long list leaves only the latest.
const MAX_WAITING: usize = 16;

/// How recently something happened in a thread, latest last; a thread with messages comes after any without.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Recency<'a> {
    /// No field of an agent tells the time. Its revision counts its changes, so the most changed one goes first.
    Agent {
        revision: u64,
        id: &'a str,
    },
    Message(Option<(i64, i32)>),
}

#[derive(Debug)]
struct Wanted {
    thread_id: String,
    by_hand: bool,
}

/// What the worker has to load; every change of it that matters wakes the worker.
#[derive(Debug, Default)]
pub(super) struct Prefetch {
    changed: Arc<Notify>,
    /// Asked for by hand, latest last.
    waiting: VecDeque<String>,
    /// Threads the current round may still load, and those it has asked for.
    round_left: usize,
    round_asked: BTreeSet<String>,
    in_flight: BTreeMap<ReadId, Wanted>,
    /// The worker has reads that were stopped, even if it could go on by the time it looks.
    was_stopped: bool,
    #[cfg(any(test, feature = "test-support"))]
    is_only_by_hand: bool,
}

impl Prefetch {
    pub(super) fn wake(&self) {
        self.changed.notify_one();
    }

    /// Lets every thread be loaded once more, up to the size of a round.
    pub(super) fn begin_round(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        if self.is_only_by_hand {
            tracing::debug!("no threads prefetched: this store was built without it");
            return;
        }
        self.round_left = ROUND_THREADS;
        self.round_asked.clear();
        self.wake();
    }

    pub(super) fn hover(&mut self, thread_id: &str) {
        self.waiting.retain(|waiting| waiting != thread_id);
        self.waiting.push_back(thread_id.to_owned());
        if self.waiting.len() > MAX_WAITING {
            let thread_id = self.waiting.pop_front();
            tracing::debug!(
                ?thread_id,
                "thread not prefetched: too many asked for after it"
            );
        }
        self.wake();
    }

    pub(super) fn end(&mut self, read: ReadId) {
        self.in_flight.remove(&read);
    }

    /// Puts back the threads in flight, for when the connection is there again, and returns their reads.
    fn stop(&mut self) -> Vec<(String, ReadId)> {
        let in_flight = std::mem::take(&mut self.in_flight);
        self.was_stopped |= !in_flight.is_empty();
        self.wake();
        let named = in_flight
            .iter()
            .map(|(read, wanted)| (wanted.thread_id.clone(), *read));
        let reads = named.collect();
        for wanted in in_flight.into_values() {
            if wanted.by_hand {
                self.hover(&wanted.thread_id);
            } else if self.round_asked.remove(&wanted.thread_id) {
                self.round_left += 1;
            }
        }
        reads
    }

    fn is_in_flight(&self, thread_id: &str) -> bool {
        let mut in_flight = self.in_flight.values();
        in_flight.any(|wanted| wanted.thread_id == thread_id)
    }
}

impl State {
    pub(super) fn stop_prefetch(&mut self) {
        for (thread_id, read) in self.prefetch.stop() {
            self.page_reads.end(&thread_id, read);
        }
    }

    fn can_prefetch(&self) -> bool {
        self.view.connection == ConnectionState::Live
            && self.table.live().any(|spec| spec.follows_everything())
    }

    /// Not shown, not being loaded, and not up to date already.
    fn wants_page(&self, pins: &PinCounts, thread_id: &str) -> bool {
        let window = self.view.transcript.thread(thread_id);
        window.is_none_or(|window| window.is_stale())
            && !self.prefetch.is_in_flight(thread_id)
            && !self.is_pinned(pins, thread_id)
    }

    fn next_wanted(&mut self, pins: &PinCounts) -> Option<Wanted> {
        while let Some(thread_id) = self.prefetch.waiting.pop_back() {
            if self.wants_page(pins, &thread_id) {
                let by_hand = true;
                return Some(Wanted { thread_id, by_hand });
            }
            tracing::trace!(%thread_id, "thread is loaded or being loaded; not prefetched");
        }
        if self.prefetch.round_left == 0 {
            return None;
        }
        let thread_id = self.most_recent_thread(pins)?.to_owned();
        self.prefetch.round_left -= 1;
        self.prefetch.round_asked.insert(thread_id.clone());
        Some(Wanted {
            thread_id,
            by_hand: false,
        })
    }

    /// The most recent thread that this round has not asked for and that wants a page.
    fn most_recent_thread(&self, pins: &PinCounts) -> Option<&str> {
        let summaries = &self.view.thread_summaries;
        let messages = summaries.iter().map(|(thread_id, summary)| {
            let at = summary.latest_at().map(|at| (at.seconds, at.nanos));
            (Recency::Message(at), thread_id.as_str())
        });
        let agents = self.view.agents.iter().filter_map(|(id, agent)| {
            let thread_id = agent.thread_id.as_str();
            let is_silent = !thread_id.is_empty() && !summaries.contains_key(thread_id);
            let revision = rrev(&agent.r#ref);
            is_silent.then_some((Recency::Agent { revision, id }, thread_id))
        });
        let has_room = self.tails.has_room_for_unvisited();
        messages
            .chain(agents)
            .filter(|(_, thread_id)| {
                !self.prefetch.round_asked.contains(*thread_id)
                    && (has_room || self.view.transcript.thread(thread_id).is_some())
                    && self.wants_page(pins, thread_id)
            })
            .max()
            .map(|(_, thread_id)| thread_id)
    }

    fn install_prefetched(
        &mut self,
        pins: &PinCounts,
        read: &PageRead,
        generation: u64,
        by_hand: bool,
        response: v1::ListTranscriptResponse,
    ) -> bool {
        let thread_id = read.thread_id();
        if !self.takes_page(thread_id, read.id(), response.at.as_ref()) {
            return false;
        }
        let is_broken = self.is_broken_read(thread_id, read.id());
        let tail = TranscriptTail::whole(thread_id, response.rows, response.page);
        let origin = TailOrigin::Prefetch { is_broken, pins };
        let is_installed = self.install_tail(tail, generation, origin);
        if is_installed && by_hand {
            self.tails.visit(thread_id);
        }
        is_installed
    }
}

impl AkortStore {
    /// Builds a store that loads no thread ahead of time by itself; `prefetch_thread` still works. For tests only.
    ///
    /// It is for fixtures that use a live store under a GPUI test scheduler, which forbids wakes from another
    /// thread: a prefetched page wakes the snapshot's observers from the runtime's thread long after the start.
    /// Call it on the new store, before `start`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn without_automatic_prefetch(self) -> Self {
        self.inner.state.lock().prefetch.is_only_by_hand = true;
        self
    }

    /// Loads the thread's newest messages unless they are loaded, for example while the pointer rests on its row.
    ///
    /// Returns at once. A repeated call loads nothing twice, and a call made offline waits for the environment.
    pub fn prefetch_thread(&self, thread_id: &str) {
        if thread_id.is_empty() {
            tracing::debug!("no thread to prefetch: the id is empty");
            return;
        }
        let operation = Operation::Prefetch(thread_id.to_owned());
        self.inner.state.submit(operation);
    }
}

/// One newest page on its way.
struct TailRead {
    inner: Arc<Inner>,
    read: PageRead,
    generation: u64,
    by_hand: bool,
}

impl TailRead {
    async fn run(self) {
        let request = Ask::newest(PAGE_ROWS).request(&self.inner.scope, self.read.thread_id());
        let response = self.inner.client.list_transcript(request).await;
        self.end(response);
    }

    fn end(self, response: Result<v1::ListTranscriptResponse, ClientError>) {
        let mut state = self.inner.state.lock();
        let has_followed = state.follow_epoch();
        // Held until the page is out, so that a thread pinned meanwhile shows it already or keeps its rows.
        let pins = self.inner.pinned_threads.lock();
        let is_installed = match response {
            Ok(page) => {
                state.install_prefetched(&pins, &self.read, self.generation, self.by_hand, page)
            }
            Err(error) => {
                tracing::debug!(%error, thread_id = %self.read.thread_id(), "thread not prefetched");
                false
            }
        };
        self.read.finish(&mut state);
        if is_installed || has_followed {
            state.publish_with(pins);
        }
    }
}

impl Inner {
    /// The reads to start now, and whether those started before must end first.
    fn next_tail_reads(self: &Arc<Self>) -> (bool, Vec<TailRead>) {
        let mut state = self.state.lock();
        let mut reads = Vec::new();
        if !state.can_prefetch() {
            if !state.prefetch.in_flight.is_empty() {
                state.stop_prefetch();
            }
            return (std::mem::take(&mut state.prefetch.was_stopped), reads);
        }
        let was_stopped = std::mem::take(&mut state.prefetch.was_stopped);
        while state.prefetch.in_flight.len() < MAX_IN_FLIGHT {
            let wanted = state.next_wanted(&self.pinned_threads.lock());
            let Some(wanted) = wanted else { break };
            let generation = state.begin_refresh();
            let read = PageRead::begin(self, &mut state, &wanted.thread_id);
            let by_hand = wanted.by_hand;
            state.prefetch.in_flight.insert(read.id(), wanted);
            reads.push(TailRead {
                inner: Arc::clone(self),
                read,
                generation,
                by_hand,
            });
        }
        (was_stopped, reads)
    }
}

/// Serves the store until it is dropped; dropping this future ends every read.
pub(super) async fn run(store: Weak<Inner>) {
    let Some(changed) = store
        .upgrade()
        .map(|inner| inner.state.lock().prefetch.changed.clone())
    else {
        return;
    };
    let mut reads = JoinSet::new();
    loop {
        let next = store.upgrade().map(|inner| inner.next_tail_reads());
        let Some((was_stopped, next)) = next else {
            return;
        };
        if was_stopped {
            reads.shutdown().await;
        }
        for read in next {
            reads.spawn(read.run());
        }
        tokio::select! {
            () = changed.notified() => {}
            Some(ended) = reads.join_next() => {
                if let Err(error) = ended {
                    tracing::warn!(%error, "prefetch of a thread failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
