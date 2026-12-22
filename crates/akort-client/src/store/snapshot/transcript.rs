//! One transcript row at a time: which window it joins, and what is known of its thread afterwards.

use std::sync::Arc;

use crate::store::StoreSnapshot;
use crate::store::bounded::{rid, rrev};
use crate::store::page_reads::{Missed, ThreadChanges};
use crate::transcripts::{
    Coverage, Fit, LoadOlder, Merged, OlderState, Page, ReadId, ThreadWindow,
};
use crate::{ClientError, v1};

impl StoreSnapshot {
    /// Takes in a live row, loaded or not, and returns it unless it says nothing new.
    pub(in crate::store) fn apply_transcript_item(
        &mut self,
        item: v1::TranscriptItem,
    ) -> Result<Option<Arc<v1::TranscriptItem>>, ClientError> {
        self.check_transcript_item(&item)?;
        Ok(self.place_transcript_item(item))
    }

    /// Counts and reports a malformed row.
    fn check_transcript_item(&mut self, item: &v1::TranscriptItem) -> Result<(), ClientError> {
        let checked =
            crate::sync::validate_transcript_attachments(&item.attachments).and_then(|()| {
                akort_proto::validate_citations(&item.citations).map_err(ClientError::from)
            });
        if let Err(error) = &checked {
            tracing::warn!(%error, thread_id = %item.thread_id, item_id = rid(&item.r#ref), "malformed transcript row refused");
            self.mark_stale("transcript");
        }
        self.note_rejection(checked)
    }

    fn place_transcript_item(
        &mut self,
        item: v1::TranscriptItem,
    ) -> Option<Arc<v1::TranscriptItem>> {
        let id = rid(&item.r#ref);
        if id.is_empty() {
            tracing::debug!(thread_id = %item.thread_id, "transcript row without an id ignored");
            return None;
        }
        let id = Arc::new(id.to_owned());
        let mut is_loaded = false;
        let mut moved_from = None;
        if let Some((owner, held)) = self.transcript.held(&id) {
            let is_newer = rrev(&held.r#ref) > rrev(&item.r#ref) && !self.is_outdated(owner);
            if is_newer || **held == item {
                tracing::trace!(item_id = %id, "stale or unchanged transcript row ignored");
                return None;
            }
            is_loaded = owner == item.thread_id;
            moved_from = (!is_loaded).then(|| owner.to_owned());
        }
        if let Some(owner) = moved_from {
            tracing::warn!(item_id = %id, from = %owner, to = %item.thread_id, "transcript row changed threads");
            self.drop_row(&owner, &id);
        }
        let thread_id = item.thread_id.clone();
        let item = Arc::new(item);
        let applied = Some(Arc::clone(&item));
        let mut waits_for_page = false;
        let fit = match self.transcript.thread(&thread_id) {
            Some(_) if is_loaded => Fit::Joins,
            Some(window) => {
                waits_for_page = !window.is_provisional();
                window.fit(item.ordinal, &id)
            }
            None => {
                let newest = self
                    .thread_summaries
                    .get(&thread_id)
                    .and_then(|known| known.newest());
                if newest.is_some_and(|newest| (item.ordinal, id.as_str()) < newest) {
                    Fit::Before
                } else {
                    Fit::Beyond
                }
            }
        };
        match fit {
            Fit::Joins => {
                Arc::make_mut(&mut self.transcript)
                    .change_thread(&thread_id, |window| window.upsert(id, item));
            }
            Fit::Before => {
                tracing::debug!(%thread_id, item_id = %id, ordinal = item.ordinal, "transcript row before the loaded window ignored");
                self.observe_unloaded(&thread_id, &id, &item);
                return applied;
            }
            Fit::Beyond if waits_for_page => {
                tracing::debug!(%thread_id, item_id = %id, ordinal = item.ordinal, "transcript row after missed messages left to the newest page");
                self.observe_unloaded(&thread_id, &id, &item);
                return applied;
            }
            Fit::Beyond => {
                let ordinal = item.ordinal;
                let mut window = ThreadWindow::from_rows([(id, item)]);
                window.set_stale(true);
                window.set_coverage(Coverage {
                    epoch: self.request_rows.epoch().cloned(),
                    generation: 0,
                });
                let replaced =
                    Arc::make_mut(&mut self.transcript).insert_thread(&thread_id, Arc::new(window));
                tracing::debug!(%thread_id, ordinal, rows_dropped = replaced.map_or(0, |window| window.len()), "transcript window starts at a live row");
                self.sync_threads_with_older(&thread_id);
            }
        }
        self.follow_window(&thread_id);
        applied
    }

    /// Whether the thread's window holds rows of an earlier stream epoch.
    pub(in crate::store) fn is_outdated(&self, thread_id: &str) -> bool {
        let held = self
            .transcript
            .thread(thread_id)
            .and_then(|window| window.coverage().epoch.as_ref());
        held.is_some() && held != self.request_rows.epoch()
    }

    /// A row outside the window can still be the thread's latest line or turn.
    fn observe_unloaded(
        &mut self,
        thread_id: &str,
        id: &Arc<String>,
        item: &Arc<v1::TranscriptItem>,
    ) {
        let Some(held) = self.thread_summaries.get(thread_id) else {
            return;
        };
        let is_outdated = held.line_row().is_some_and(|row| {
            rid(&row.r#ref) == id.as_str() && rrev(&row.r#ref) > rrev(&item.r#ref)
        });
        if is_outdated {
            return;
        }
        let mut next = held.clone();
        next.observe(id, item);
        if next != *held {
            Arc::make_mut(&mut self.thread_summaries).insert(thread_id.to_owned(), next);
        }
    }

    /// Brings the thread's summary in line with its window.
    pub(in crate::store) fn follow_window(&mut self, thread_id: &str) {
        let Some(window) = self.transcript.thread(thread_id) else {
            return;
        };
        let held = self.thread_summaries.get(thread_id);
        let mut next = held.cloned().unwrap_or_default();
        next.follow(window);
        if held != Some(&next) {
            Arc::make_mut(&mut self.thread_summaries).insert(thread_id.to_owned(), next);
        }
    }

    /// Keeps `threads_with_older` equal to what the thread's window says.
    pub(in crate::store) fn sync_threads_with_older(&mut self, thread_id: &str) {
        let has_older = self
            .transcript
            .thread(thread_id)
            .is_some_and(|window| window.older().has_more);
        if has_older == self.threads_with_older.contains(thread_id) {
            return;
        }
        let threads = Arc::make_mut(&mut self.threads_with_older);
        if has_older {
            threads.insert(thread_id.to_owned());
        } else {
            threads.remove(thread_id);
        }
    }

    /// Changes the older state of a resident thread and of `threads_with_older` with it.
    pub(in crate::store) fn change_older(
        &mut self,
        thread_id: &str,
        change: impl FnOnce(&mut OlderState),
    ) {
        Arc::make_mut(&mut self.transcript)
            .change_thread(thread_id, |window| change(window.older_mut()));
        self.sync_threads_with_older(thread_id);
    }

    /// Shows a load of older messages, or says why none may begin.
    pub(in crate::store) fn begin_older(
        &mut self,
        thread_id: &str,
        load: ReadId,
    ) -> Result<(), LoadOlder> {
        let window = self
            .transcript
            .thread(thread_id)
            .ok_or(LoadOlder::NotResident)?;
        if window.older().loading {
            return Err(LoadOlder::AlreadyLoading);
        }
        // What a stale window says about older messages is not confirmed, so a load may still find some.
        if !window.older().has_more && !window.is_stale() {
            return Err(LoadOlder::NothingOlder);
        }
        self.change_older(thread_id, |older| older.begin_load(load));
        Ok(())
    }

    /// Ends the load if the window still waits for it; `false` when something else ended it first.
    pub(in crate::store) fn end_older(&mut self, thread_id: &str, load: ReadId) -> bool {
        let is_current = self.is_loading_older(thread_id, load);
        if is_current {
            self.change_older(thread_id, OlderState::end_load);
        }
        is_current
    }

    pub(in crate::store) fn is_loading_older(&self, thread_id: &str, load: ReadId) -> bool {
        let window = self.transcript.thread(thread_id);
        window.is_some_and(|window| window.older().load == Some(load))
    }

    /// Ends the older page in flight for the thread's window, if there is one.
    pub(in crate::store) fn supersede_window(&mut self, thread_id: &str, generation: u64) {
        Arc::make_mut(&mut self.transcript)
            .change_thread(thread_id, |window| window.supersede(generation));
    }

    /// Puts a page of older rows in front of the thread's window.
    pub(in crate::store) fn merge_older_page(&mut self, thread_id: &str, page: Page) -> Merged {
        let merged = Arc::make_mut(&mut self.transcript)
            .change_thread(thread_id, |window| window.merge_older(page));
        self.sync_threads_with_older(thread_id);
        self.follow_window(thread_id);
        merged.unwrap_or_default()
    }

    /// Shows that the thread's rows wait for a refresh; returns whether they did not before.
    pub(in crate::store) fn mark_thread_stale(&mut self, thread_id: &str) -> bool {
        let window = self.transcript.thread(thread_id);
        if window.is_none_or(|window| window.is_stale()) {
            return false;
        }
        Arc::make_mut(&mut self.transcript)
            .change_thread(thread_id, |window| window.set_stale(true));
        true
    }

    pub(super) fn delete_transcript_item(&mut self, id: &str) {
        self.forget_request_row(id);
        match self.transcript.held(id).map(|(owner, _)| owner.to_owned()) {
            Some(thread_id) => self.drop_row(&thread_id, id),
            None => tracing::debug!(item_id = %id, "deleted transcript row was not loaded"),
        }
    }

    fn drop_row(&mut self, thread_id: &str, id: &str) {
        let transcript = Arc::make_mut(&mut self.transcript);
        let says_nothing = transcript.change_thread(thread_id, |window| {
            window.remove(id);
            window.is_blank() || window.is_empty() && window.is_provisional()
        });
        if says_nothing == Some(true) {
            transcript.remove_thread(thread_id);
            Arc::make_mut(&mut self.thread_summaries).remove(thread_id);
            self.sync_threads_with_older(thread_id);
        } else {
            self.follow_window(thread_id);
        }
    }

    /// Makes a listed page of one thread fit to install: what is known to be newer stands in for its copy.
    ///
    /// `changes` are the live changes since the page was asked for.
    pub(in crate::store) fn admit_page(
        &mut self,
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        info: Option<v1::PageInfo>,
        changes: Option<&ThreadChanges>,
    ) -> Page {
        let mut admitted = Vec::with_capacity(rows.len());
        for item in rows {
            if self.check_transcript_item(&item).is_err() {
                continue;
            }
            let id = rid(&item.r#ref).to_owned();
            if id.is_empty() || item.thread_id != thread_id {
                tracing::warn!(%thread_id, item_id = %id, listed_thread = %item.thread_id, "listed transcript row of no or another thread refused");
                self.rejected_malformed_events = self.rejected_malformed_events.saturating_add(1);
                continue;
            }
            let mut item = Arc::new(item);
            match changes.and_then(|changes| changes.get(&id)) {
                Some(Missed::Deleted { .. }) => {
                    tracing::debug!(%thread_id, item_id = %id, "listed transcript row was deleted while its page was in flight");
                    continue;
                }
                Some(Missed::Changed(row)) if rrev(&row.r#ref) >= rrev(&item.r#ref) => {
                    tracing::debug!(%thread_id, item_id = %id, "listed transcript row was changed while its page was in flight");
                    item = Arc::clone(row);
                }
                _ => {}
            }
            let held = self
                .transcript
                .held(&id)
                .map(|(owner, held)| (owner.to_owned(), Arc::clone(held)));
            if let Some((owner, held)) = held {
                let is_newer = rrev(&held.r#ref) > rrev(&item.r#ref) && !self.is_outdated(&owner);
                match (owner == thread_id, is_newer) {
                    (true, true) => {
                        tracing::debug!(%thread_id, item_id = %id, "listed transcript row is older than the loaded one");
                        item = held;
                    }
                    (true, false) => {}
                    (false, true) => {
                        tracing::debug!(%thread_id, item_id = %id, now = %owner, "listed transcript row has left the thread");
                        continue;
                    }
                    (false, false) => {
                        tracing::warn!(item_id = %id, from = %owner, to = %thread_id, "transcript row changed threads");
                        self.drop_row(&owner, &id);
                    }
                }
            }
            admitted.push((Arc::new(id), item));
        }
        Page::new(admitted, info)
    }

    /// Marks every window that holds rows of the `ended` epoch or an earlier one; returns how many.
    pub(in crate::store) fn outdate_windows(&mut self, ended: &Arc<str>, generation: u64) -> usize {
        let resident: Vec<String> = self
            .transcript
            .threads()
            .map(|(thread_id, _)| thread_id.to_owned())
            .collect();
        for thread_id in &resident {
            Arc::make_mut(&mut self.transcript).change_thread(thread_id, |window| {
                window.supersede(generation);
                *window.older_mut() = OlderState {
                    has_more: window.older().has_more,
                    ..OlderState::default()
                };
                let mut coverage = window.coverage().clone();
                coverage.epoch.get_or_insert_with(|| Arc::clone(ended));
                window.set_coverage(coverage);
                window.set_stale(true);
            });
        }
        resident.len()
    }
}

/// Fixture access to what only a host answer sets in the store.
#[cfg(feature = "test-support")]
impl StoreSnapshot {
    /// Sets what a thread's window says about older messages, and `threads_with_older` with it.
    pub fn set_thread_older(&mut self, thread_id: &str, older: OlderState) {
        self.ensure_window(thread_id);
        self.change_older(thread_id, |held| *held = older);
    }

    /// Marks a thread's window as waiting for a refresh, or not.
    pub fn set_thread_stale(&mut self, thread_id: &str, stale: bool) {
        self.ensure_window(thread_id);
        Arc::make_mut(&mut self.transcript)
            .change_thread(thread_id, |window| window.set_stale(stale));
    }

    fn ensure_window(&mut self, thread_id: &str) {
        if self.transcript.thread(thread_id).is_none() {
            Arc::make_mut(&mut self.transcript).insert_thread(thread_id, Arc::default());
        }
    }
}
