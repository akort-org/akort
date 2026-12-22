//! Which threads' messages arrive live without a gap, and what is marked stale once they no longer do.

use std::collections::BTreeSet;

use crate::store::State;
use crate::store::transcript_tail::whole_thread;

/// What the unbroken interests delivered at the last look.
#[derive(Debug, Default)]
pub(in crate::store) struct Feeds {
    /// Every thread's messages arrive.
    follows_all: bool,
    /// The threads with an unbroken interest of their own.
    threads: BTreeSet<String>,
}

impl Feeds {
    pub(in crate::store) fn follows_thread(&self, thread_id: &str) -> bool {
        self.threads.contains(thread_id)
    }
}

impl State {
    /// Call it whenever an interest may have started, stopped or lost its place, before any later row is reduced.
    ///
    /// A window that missed changes goes stale. That can happen at both ends of a gap: rows loaded while the
    /// environment's interest was down may be older than the cut it starts from.
    pub(in crate::store) fn follow_feeds(&mut self) {
        let mut now = Feeds::default();
        for spec in self.table.unbroken() {
            now.follows_all |= spec.follows_everything();
            if let Some(thread_id) = whole_thread(spec) {
                now.threads.insert(thread_id.to_owned());
            }
        }
        let last = std::mem::replace(&mut self.feeds, now);
        let is_turn = last.follows_all != self.feeds.follows_all;
        let left: Vec<String> = if is_turn {
            self.page_reads.break_all();
            let threads = self.view.transcript.threads();
            threads.map(|(id, _)| id.to_owned()).collect()
        } else if self.feeds.follows_all {
            Vec::new()
        } else {
            last.threads.into_iter().collect()
        };
        let mut marked = 0;
        for thread_id in &left {
            if !self.feeds.follows_thread(thread_id) {
                marked += usize::from(self.view.mark_thread_stale(thread_id));
            }
        }
        if marked > 0 {
            tracing::info!(
                threads = marked,
                "loaded messages may lack newer ones; they wait for a newest page"
            );
        }
        if is_turn && self.feeds.follows_all {
            self.prefetch.begin_round();
        }
        self.prefetch.wake();
    }
}
