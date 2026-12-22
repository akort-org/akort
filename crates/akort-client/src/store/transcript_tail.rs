//! The newest page of a thread, installed as one unit, and what else decides which run of messages a window holds.

use std::sync::Arc;

use super::bounded::rid;
use super::hot_tail::PinCounts;
use super::load::scope_of;
use super::page_reads::{Missed, ThreadChanges};
use super::state_cell::StateGuard;
use super::{State, StoreSnapshot};
use crate::sync::{Collection, InterestPhase, InterestSpec};
use crate::transcripts::{Coverage, Merged, Page, ReadId};
use crate::v1;

/// The newest page of one whole thread.
#[derive(Debug)]
pub(super) struct TranscriptTail {
    thread_id: String,
    rows: Vec<v1::TranscriptItem>,
    page: Option<v1::PageInfo>,
}

/// Who asked for a newest page, which decides what it may do to the loaded rows.
#[derive(Clone, Copy)]
pub(super) enum TailOrigin<'a> {
    /// An interest in the thread, which buffered every change since it asked.
    Interest,
    /// Nobody waits for the page, so rows somebody reads never make way for it.
    Prefetch {
        is_broken: bool,
        pins: &'a PinCounts,
    },
}

/// The thread whose window the interest fills; `None` when it lists anything but one whole thread.
pub(super) fn whole_thread(spec: &InterestSpec) -> Option<&str> {
    let thread_id = spec.target.thread_id.as_deref();
    let is_whole = spec.collection == Collection::Transcript && spec.filter.is_empty();
    thread_id.filter(|id| is_whole && !id.is_empty())
}

impl TranscriptTail {
    /// The newest page of a thread, asked for with no other scope.
    pub(super) fn whole(
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        page: Option<v1::PageInfo>,
    ) -> Self {
        Self {
            thread_id: thread_id.to_owned(),
            rows,
            page,
        }
    }

    /// Gives the rows back unless the interest shows one whole thread.
    pub(super) fn of(
        spec: &InterestSpec,
        rows: Vec<v1::TranscriptItem>,
        mut page: Option<v1::PageInfo>,
    ) -> Result<Self, Vec<v1::TranscriptItem>> {
        let Some(thread_id) = whole_thread(spec) else {
            return Err(rows);
        };
        // The host binds a token to the project in the target, which an older page does not name.
        if let Some(page) = &mut page
            && scope_of(spec.target.project_id.as_deref()).is_some()
        {
            page.next_page_token.clear();
        }
        Ok(Self {
            thread_id: thread_id.to_owned(),
            rows,
            page,
        })
    }
}

impl State {
    pub(super) fn note_transcript_tail(&mut self, tail: TranscriptTail, generation: u64) {
        self.install_tail(tail, generation, TailOrigin::Interest);
    }

    /// Installs the page unless a later-issued load of the thread already did; returns whether it did.
    ///
    /// A page that is dropped leaves no trace in the order of loads, so an earlier-issued one can still land.
    pub(super) fn install_tail(
        &mut self,
        tail: TranscriptTail,
        generation: u64,
        origin: TailOrigin<'_>,
    ) -> bool {
        let TranscriptTail {
            thread_id,
            rows,
            page,
        } = tail;
        self.sync_transcript_epoch();
        let key = format!("transcript_tail:{thread_id}");
        if self.is_superseded(&key, generation) {
            tracing::debug!(%thread_id, rows = rows.len(), "newest page of an earlier load dropped");
            return false;
        }
        let page = self.admit_newest_page(&thread_id, rows, page);
        let is_broken = match origin {
            TailOrigin::Interest => false,
            TailOrigin::Prefetch { is_broken, pins } => {
                if self.is_read(pins, &thread_id) && !self.view.continues_window(&thread_id, &page)
                {
                    tracing::debug!(%thread_id, "prefetched page does not continue the messages on screen; dropped");
                    return false;
                }
                is_broken
            }
        };
        self.accept_generation(&key, generation);
        self.place_newest_page(&thread_id, page, is_broken);
        true
    }

    /// Whether somebody looks at the thread's loaded rows or pages through them.
    fn is_read(&self, pins: &PinCounts, thread_id: &str) -> bool {
        let window = self.view.transcript.thread(thread_id);
        window.is_some_and(|window| {
            !window.is_empty() && (window.older().loading || self.is_pinned(pins, thread_id))
        })
    }

    /// Whether the read lost changes that nothing else delivers: an interest in the thread buffers its own.
    pub(super) fn is_broken_read(&self, thread_id: &str, read: ReadId) -> bool {
        self.page_reads.is_broken(thread_id, read) && !self.feeds.follows_thread(thread_id)
    }

    /// Whether the host read the page in another stream epoch than the one the store follows.
    pub(super) fn is_foreign_page(&self, at: Option<&v1::Cursor>) -> bool {
        let epoch = at.map_or("", |at| &at.stream_epoch);
        !epoch.is_empty() && self.table.epoch().is_some_and(|known| known != epoch)
    }

    /// Returns how many rows came in before those loaded; all of them when the page replaced the window.
    pub(super) fn install_newest_page(
        &mut self,
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        info: Option<v1::PageInfo>,
        is_broken: bool,
    ) -> usize {
        let page = self.admit_newest_page(thread_id, rows, info);
        self.place_newest_page(thread_id, page, is_broken)
    }

    fn admit_newest_page(
        &mut self,
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        info: Option<v1::PageInfo>,
    ) -> Page {
        let changes = self.page_reads.changes(thread_id);
        self.view.admit_page(thread_id, rows, info, changes)
    }

    /// The window of a broken read stays stale, because messages after the page may be missing.
    fn place_newest_page(&mut self, thread_id: &str, page: Page, is_broken: bool) -> usize {
        let generation = self.begin_refresh();
        let changes = self.page_reads.changes(thread_id);
        self.view
            .install_newest_page(thread_id, page, changes, generation, is_broken)
    }

    /// Ends the older page in flight once no interest shows the thread any more; its newest rows stay.
    pub(super) fn leave_thread(&mut self, thread_id: &str) {
        self.tails.visit(thread_id);
        if self.is_shown(thread_id) || self.view.transcript.thread(thread_id).is_none() {
            return;
        }
        let generation = self.begin_refresh();
        self.view.supersede_window(thread_id, generation);
    }

    /// Reopens every live interest in a thread, for a newest page of the epoch that has just begun.
    fn reload_threads(&mut self) -> Vec<v1::ClientFrame> {
        let live: Vec<String> = self
            .table
            .statuses()
            .into_iter()
            .filter(|status| status.phase == InterestPhase::Live)
            .map(|status| status.interest_id)
            .filter(|id| self.table.spec(id).and_then(whole_thread).is_some())
            .collect();
        live.iter().filter_map(|id| self.table.rebase(id)).collect()
    }
}

impl StateGuard<'_> {
    /// Follows the stream epoch and loads the open threads again when it changed; returns whether it did.
    pub(super) fn follow_epoch(&mut self) -> bool {
        let is_new = self.sync_transcript_epoch();
        if is_new {
            let frames = self.reload_threads();
            self.follow_feeds();
            for frame in frames {
                self.send(frame);
            }
        }
        is_new
    }
}

impl StoreSnapshot {
    /// Whether the page overlaps or touches the loaded rows, and both are of one stream epoch.
    fn continues_window(&self, thread_id: &str, page: &Page) -> bool {
        let window = self.transcript.thread(thread_id);
        !self.is_outdated(thread_id) && window.is_none_or(|window| window.meets(page))
    }

    /// Merges the page into the window it meets, or starts the window over: a window never keeps a gap.
    ///
    /// The first page of a stream epoch always starts it over.
    fn install_newest_page(
        &mut self,
        thread_id: &str,
        page: Page,
        changes: Option<&ThreadChanges>,
        generation: u64,
        is_broken: bool,
    ) -> usize {
        let is_outdated = self.is_outdated(thread_id);
        let epoch = self.request_rows.epoch().cloned();
        if is_outdated {
            Arc::make_mut(&mut self.thread_summaries).remove(thread_id);
        }
        let transcript = Arc::make_mut(&mut self.transcript);
        if transcript.thread(thread_id).is_none() {
            transcript.insert_thread(thread_id, Arc::default());
        }
        let added = transcript.change_thread(thread_id, |window| {
            let held = window.coverage().generation;
            let merges = !is_outdated && (!page.has_more || window.meets(&page));
            // A page without a usable row does not say where the messages after it start, unless nothing is before them.
            let next = match page.last() {
                Some((ordinal, _)) => Some(ordinal.saturating_add(1)),
                None => (!page.has_more).then_some(0),
            };
            let is_other_run;
            let added;
            if merges {
                let could_load = window.older().has_more;
                let Merged { removed, added_before } = window.merge_newest(page);
                if removed > 0 {
                    tracing::info!(%thread_id, removed, "loaded messages are gone from the host's newest page");
                }
                is_other_run = held == 0 || added_before > 0 || could_load != window.older().has_more;
                added = Some(added_before);
            } else {
                let rows_dropped = window.len();
                window.replace_with(page);
                added = None;
                is_other_run = true;
                tracing::info!(%thread_id, rows_dropped, rows = window.len(), is_outdated, "newest page does not continue the loaded messages; window replaced");
            }
            // The window may have been evicted since the page was asked for, and these rows with it.
            let later = changes.zip(next).map(|(changes, next)| rows_from(changes, next, is_broken));
            for row in later.unwrap_or_default() {
                window.upsert(Arc::new(rid(&row.r#ref).to_owned()), row);
            }
            window.set_stale(is_broken);
            window.set_coverage(Coverage {
                epoch,
                generation: if is_other_run { generation } else { held },
            });
            added.unwrap_or(window.len())
        });
        self.sync_threads_with_older(thread_id);
        self.follow_window(thread_id);
        added.unwrap_or(0)
    }
}

/// The live rows from ordinal `next` on: they arrived after the host read the page before them.
///
/// When changes were lost meanwhile, only the unbroken run that starts at `next` continues the page.
fn rows_from(changes: &ThreadChanges, next: u64, is_broken: bool) -> Vec<Arc<v1::TranscriptItem>> {
    let mut rows: Vec<_> = changes
        .values()
        .filter_map(|change| match change {
            Missed::Changed(row) if row.ordinal >= next => Some(Arc::clone(row)),
            _ => None,
        })
        .collect();
    rows.sort_by_key(|row| row.ordinal);
    if is_broken {
        let run = rows.iter().zip(next..);
        let run = run.take_while(|(row, ordinal)| row.ordinal == *ordinal);
        rows.truncate(run.count());
    }
    rows
}
