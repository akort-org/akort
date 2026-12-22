//! Which threads have messages older than the ones loaded.

use std::sync::Arc;

use super::State;
use super::load::scope_of;
use crate::sync::InterestSpec;
use crate::v1;

/// What the newest page of one thread said about the messages before it.
#[derive(Debug)]
pub(super) struct TranscriptTail {
    thread_id: String,
    has_more: bool,
    /// All messages of the thread, when the host counts them.
    total: Option<u64>,
}

impl TranscriptTail {
    /// `None` unless the interest shows one whole thread.
    pub(super) fn of(spec: &InterestSpec, page: Option<&v1::PageInfo>) -> Option<Self> {
        let thread_id = scope_of(spec.target.thread_id.as_deref())?;
        spec.filter.is_empty().then(|| Self {
            thread_id,
            has_more: page.is_some_and(|page| page.has_more),
            total: page.and_then(|page| page.total_count_hint),
        })
    }
}

impl State {
    /// Marks or clears the thread once the page's rows are in the view, unless a later-issued load already did.
    pub(super) fn note_transcript_tail(&mut self, tail: TranscriptTail, generation: u64) {
        let TranscriptTail {
            thread_id,
            has_more,
            total,
        } = tail;
        if !self.accept_generation(&format!("transcript_tail:{thread_id}"), generation) {
            return;
        }
        // A short page of a thread that a longer one already loaded in full leaves nothing out.
        let has_older = has_more
            && total.is_none_or(|total| {
                let rows = self.view.transcript.values();
                let loaded = rows.filter(|item| item.thread_id == thread_id).count();
                (loaded as u64) < total
            });
        if has_older == self.view.threads_with_older.contains(&thread_id) {
            return;
        }
        let threads = Arc::make_mut(&mut self.view.threads_with_older);
        if has_older {
            threads.insert(thread_id);
        } else {
            threads.remove(&thread_id);
        }
    }
}
