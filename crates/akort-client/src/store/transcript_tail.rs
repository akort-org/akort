//! The newest page of a thread, installed as one unit, and what else decides which run of messages a window holds.

use std::sync::Arc;

use super::bounded::rid;
use super::hot_tail::PinnedThreads;
use super::load::scope_of;
use super::page_reads::{Missed, ThreadChanges};
use super::state_cell::StateGuard;
use super::{State, StoreSnapshot};
use crate::sync::{Collection, InterestPhase, InterestSpec};
use crate::transcripts::{Coverage, Merged, Page};
use crate::v1;

/// The newest page of one whole thread.
#[derive(Debug)]
pub(super) struct TranscriptTail {
    thread_id: String,
    rows: Vec<v1::TranscriptItem>,
    page: Option<v1::PageInfo>,
}

/// The thread whose window the interest fills; `None` when it lists anything but one whole thread.
pub(super) fn whole_thread(spec: &InterestSpec) -> Option<&str> {
    let thread_id = spec.target.thread_id.as_deref();
    let is_whole = spec.collection == Collection::Transcript && spec.filter.is_empty();
    thread_id.filter(|id| is_whole && !id.is_empty())
}

impl TranscriptTail {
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
    /// Installs the page unless a later-issued load of the thread already did.
    pub(super) fn note_transcript_tail(&mut self, tail: TranscriptTail, generation: u64) {
        let TranscriptTail {
            thread_id,
            rows,
            page,
        } = tail;
        self.sync_transcript_epoch();
        if !self.accept_generation(&format!("transcript_tail:{thread_id}"), generation) {
            tracing::debug!(%thread_id, rows = rows.len(), "newest page of an earlier load dropped");
            return;
        }
        self.install_newest_page(&thread_id, rows, page);
    }

    /// Returns how many rows came in before those loaded; all of them when the page replaced the window.
    pub(super) fn install_newest_page(
        &mut self,
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        info: Option<v1::PageInfo>,
    ) -> usize {
        let generation = self.begin_refresh();
        let changes = self.page_reads.changes(thread_id);
        let page = self.view.admit_page(thread_id, rows, info, changes);
        self.view
            .install_newest_page(thread_id, page, changes, generation)
    }

    /// Ends the older page in flight once no interest shows the thread any more; its rows stay.
    pub(super) fn leave_thread(&mut self, thread_id: &str) {
        let is_shown = |spec| whole_thread(spec) == Some(thread_id);
        if self.table.specs().any(is_shown) || self.view.transcript.thread(thread_id).is_none() {
            return;
        }
        let generation = self.begin_refresh();
        self.view.supersede_window(thread_id, generation);
    }

    /// Keeps the newest `rows` messages of a thread, and every message of a pinned one; returns how many it dropped.
    #[cfg_attr(not(test), expect(dead_code, reason = "the hot tail trims with it"))]
    pub(super) fn trim_thread(
        &mut self,
        pins: &PinnedThreads,
        thread_id: &str,
        rows: usize,
    ) -> usize {
        let window = self.view.transcript.thread(thread_id);
        if window.is_none_or(|window| window.len() <= rows) || pins.contains(thread_id) {
            return 0;
        }
        let generation = self.begin_refresh();
        let dropped = Arc::make_mut(&mut self.view.transcript).change_thread(thread_id, |window| {
            let dropped = window.trim_front_to(rows);
            window.supersede(generation);
            dropped
        });
        self.view.sync_threads_with_older(thread_id);
        let dropped = dropped.unwrap_or(0);
        tracing::debug!(%thread_id, dropped, kept = rows, "oldest loaded messages dropped");
        dropped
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
            for frame in self.reload_threads() {
                self.send(frame);
            }
        }
        is_new
    }
}

impl StoreSnapshot {
    /// Merges the page into the window it meets, or starts the window over: a window never keeps a gap.
    ///
    /// The first page of a stream epoch always starts it over.
    fn install_newest_page(
        &mut self,
        thread_id: &str,
        page: Page,
        changes: Option<&ThreadChanges>,
        generation: u64,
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
            let is_other_run;
            let added;
            if merges {
                let could_load = window.older().has_more;
                let Merged { removed, added_before } = window.merge_newest(page);
                if removed > 0 {
                    tracing::info!(%thread_id, removed, "loaded messages are gone from the host's newest page");
                }
                added = added_before;
                is_other_run = held == 0 || added > 0 || could_load != window.older().has_more;
            } else {
                let rows_dropped = window.len();
                let next = page.last().map_or(0, |(ordinal, _)| ordinal.saturating_add(1));
                window.replace_with(page);
                for row in changes.map(|changes| rows_from(changes, next)).unwrap_or_default() {
                    window.upsert(Arc::new(rid(&row.r#ref).to_owned()), row);
                }
                added = window.len();
                is_other_run = true;
                tracing::info!(%thread_id, rows_dropped, rows = added, is_outdated, "newest page does not continue the loaded messages; window replaced");
            }
            window.set_stale(false);
            window.set_coverage(Coverage {
                epoch,
                generation: if is_other_run { generation } else { held },
            });
            added
        });
        self.sync_threads_with_older(thread_id);
        self.follow_window(thread_id);
        added.unwrap_or(0)
    }
}

/// The run of live rows that starts at ordinal `next`: they arrived after the host read the page before them.
fn rows_from(changes: &ThreadChanges, next: u64) -> Vec<Arc<v1::TranscriptItem>> {
    let mut rows: Vec<_> = changes
        .values()
        .filter_map(|change| match change {
            Missed::Changed(row) if row.ordinal >= next => Some(Arc::clone(row)),
            _ => None,
        })
        .collect();
    rows.sort_by_key(|row| row.ordinal);
    let run = rows
        .iter()
        .zip(next..)
        .take_while(|(row, ordinal)| row.ordinal == *ordinal)
        .count();
    rows.truncate(run);
    rows
}
