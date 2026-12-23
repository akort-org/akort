//! Pages of messages in flight, and what changed in their threads since they were asked for.
//!
//! A page shows its thread as it was when the host read it. Live changes that arrive before the page does
//! are kept here, so that installing it brings back no deleted row and no older revision.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::bounded::{rid, rrev};
use super::{Inner, State};
use crate::transcripts::ReadId;
use crate::{ClientError, v1};

/// The last change of one row while a page of its thread was in flight.
#[derive(Debug)]
pub(super) enum Missed {
    /// The host names no revision, so this is the one of the loaded row, or 0.
    Deleted {
        revision: u64,
    },
    Changed(Arc<v1::TranscriptItem>),
}

/// By row id.
pub(super) type ThreadChanges = BTreeMap<String, Missed>;

#[derive(Debug, Default)]
struct Read {
    /// An interest asked, and its generation decides whether the page may still land.
    is_of_interest: bool,
    /// Changes were lost since it began.
    is_broken: bool,
}

#[derive(Debug, Default)]
struct ThreadReads {
    in_flight: BTreeMap<ReadId, Read>,
    changes: ThreadChanges,
}

/// Only threads with a page in flight have an entry.
#[derive(Debug, Default)]
pub(super) struct PageReads(BTreeMap<String, ThreadReads>);

impl PageReads {
    pub(super) fn begin(&mut self, thread_id: &str, read: ReadId) {
        self.insert(thread_id, read, false);
    }

    fn insert(&mut self, thread_id: &str, read: ReadId, is_of_interest: bool) {
        let thread = self.0.entry(thread_id.to_owned()).or_default();
        let entry = Read {
            is_of_interest,
            is_broken: false,
        };
        thread.in_flight.insert(read, entry);
    }

    /// Ends a read; the changes of a thread go with its last one. Ending a read twice does nothing.
    pub(super) fn end(&mut self, thread_id: &str, read: ReadId) {
        if let Some(thread) = self.0.get_mut(thread_id) {
            thread.in_flight.remove(&read);
            if thread.in_flight.is_empty() {
                self.0.remove(thread_id);
            }
        }
    }

    pub(super) fn changes(&self, thread_id: &str) -> Option<&ThreadChanges> {
        self.0.get(thread_id).map(|thread| &thread.changes)
    }

    /// From here on `changes` may lack some of what happened to a thread during the reads in flight.
    pub(super) fn break_all(&mut self) {
        for thread in self.0.values_mut() {
            for read in thread.in_flight.values_mut() {
                read.is_broken = true;
            }
        }
    }

    pub(super) fn is_broken(&self, thread_id: &str, read: ReadId) -> bool {
        self.read(thread_id, read)
            .is_some_and(|read| read.is_broken)
    }

    fn read(&self, thread_id: &str, read: ReadId) -> Option<&Read> {
        self.0.get(thread_id)?.in_flight.get(&read)
    }

    /// The reads in flight that no interest guards, by thread.
    fn unguarded(&self) -> Vec<(String, ReadId)> {
        let of_thread = |(thread_id, thread): (&String, &ThreadReads)| {
            let reads = thread.in_flight.iter();
            let unguarded = reads.filter(|(_, read)| !read.is_of_interest);
            let named = unguarded.map(|(id, _)| (thread_id.clone(), *id));
            named.collect::<Vec<_>>()
        };
        self.0.iter().flat_map(of_thread).collect()
    }

    /// Revisions of another stream epoch say nothing about its pages.
    pub(super) fn forget_changes(&mut self) {
        for thread in self.0.values_mut() {
            thread.changes.clear();
        }
    }

    fn note_row(&mut self, row: &Arc<v1::TranscriptItem>) {
        let Some(thread) = self.0.get_mut(&row.thread_id) else {
            return;
        };
        let id = rid(&row.r#ref);
        let revision = rrev(&row.r#ref);
        let is_late = match thread.changes.get(id) {
            // Another interest may still replay an edit from before the deletion.
            Some(Missed::Deleted { revision: held }) => *held > 0 && revision <= *held,
            Some(Missed::Changed(held)) => rrev(&held.r#ref) > revision,
            None => false,
        };
        if !is_late {
            let change = Missed::Changed(Arc::clone(row));
            thread.changes.insert(id.to_owned(), change);
        }
    }

    /// A deletion does not name its thread.
    fn note_deleted(&mut self, id: &str, revision: u64) {
        for thread in self.0.values_mut() {
            let known = match thread.changes.get(id) {
                Some(Missed::Deleted { revision }) => *revision,
                Some(Missed::Changed(row)) => rrev(&row.r#ref),
                None => 0,
            };
            let revision = revision.max(known);
            let change = Missed::Deleted { revision };
            thread.changes.insert(id.to_owned(), change);
        }
    }
}

impl State {
    pub(super) fn apply_transcript_row(
        &mut self,
        item: v1::TranscriptItem,
    ) -> Result<(), ClientError> {
        if let Some(row) = self.view.apply_transcript_item(item)? {
            self.page_reads.note_row(&row);
        }
        Ok(())
    }

    /// Ends every read that no interest guards; call it in the reduction that shows why their pages come too late.
    ///
    /// Older messages stop loading but keep their place, and prefetched threads wait for the next chance.
    pub(super) fn end_reads(&mut self) {
        self.stop_prefetch();
        for (thread_id, read) in self.page_reads.unguarded() {
            self.end_older(&thread_id, read);
        }
    }

    /// The one check of a page that arrives: its read was not ended, and the host read it in the epoch the store follows.
    pub(super) fn takes_page(
        &self,
        thread_id: &str,
        read: ReadId,
        at: Option<&v1::Cursor>,
    ) -> bool {
        let is_ended = self.page_reads.read(thread_id, read).is_none();
        let epoch = at.map_or("", |at| &at.stream_epoch);
        let is_foreign =
            !epoch.is_empty() && self.table.epoch().is_some_and(|known| known != epoch);
        if is_ended || is_foreign {
            tracing::debug!(%thread_id, is_ended, is_foreign, "page of messages came too late; dropped");
        }
        !is_ended && !is_foreign
    }

    /// Call it before the row leaves its window.
    pub(super) fn note_deleted_row(&mut self, deleted: &v1::Ref) {
        if self.page_reads.0.is_empty()
            || !matches!(deleted.kind.as_str(), "transcript_item" | "transcript")
        {
            return;
        }
        let held = self.view.transcript.held(&deleted.id);
        let revision = held.map_or(0, |(_, row)| rrev(&row.r#ref));
        self.page_reads
            .note_deleted(&deleted.id, revision.max(deleted.revision));
    }
}

/// One newest page in flight; dropping it ends the read.
pub(super) struct PageRead {
    inner: Arc<Inner>,
    thread_id: String,
    read: ReadId,
    is_finished: bool,
}

impl PageRead {
    pub(super) fn begin(inner: &Arc<Inner>, state: &mut State, thread_id: &str) -> Self {
        Self::start(inner, state, thread_id, false)
    }

    pub(super) fn for_interest(inner: &Arc<Inner>, state: &mut State, thread_id: &str) -> Self {
        Self::start(inner, state, thread_id, true)
    }

    fn start(inner: &Arc<Inner>, state: &mut State, thread_id: &str, is_of_interest: bool) -> Self {
        let read = ReadId::next();
        state.page_reads.insert(thread_id, read, is_of_interest);
        Self {
            inner: Arc::clone(inner),
            thread_id: thread_id.to_owned(),
            read,
            is_finished: false,
        }
    }

    pub(super) fn id(&self) -> ReadId {
        self.read
    }

    pub(super) fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub(super) fn finish(mut self, state: &mut State) {
        self.is_finished = true;
        self.end(state);
    }

    fn end(&self, state: &mut State) {
        state.page_reads.end(&self.thread_id, self.read);
        state.prefetch.end(self.read);
    }
}

impl Drop for PageRead {
    fn drop(&mut self) {
        if !self.is_finished {
            self.end(&mut self.inner.state.lock());
        }
    }
}
