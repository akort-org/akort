//! One transcript row at a time: which window it joins, and what is known of its thread afterwards.

use std::sync::Arc;

use crate::store::StoreSnapshot;
use crate::store::bounded::{rid, rrev};
use crate::transcripts::{Coverage, Fit, OlderState, Page, ThreadWindow};
use crate::{ClientError, v1};

impl StoreSnapshot {
    pub(in crate::store) fn apply_transcript_item(
        &mut self,
        item: v1::TranscriptItem,
    ) -> Result<(), ClientError> {
        self.check_transcript_item(&item)?;
        self.place_transcript_item(item);
        Ok(())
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

    fn place_transcript_item(&mut self, item: v1::TranscriptItem) {
        let id = rid(&item.r#ref);
        if id.is_empty() {
            tracing::debug!(thread_id = %item.thread_id, "transcript row without an id ignored");
            return;
        }
        let id = Arc::new(id.to_owned());
        let mut is_loaded = false;
        let mut moved_from = None;
        if let Some((owner, held)) = self.transcript.held(&id) {
            if rrev(&held.r#ref) > rrev(&item.r#ref) || **held == item {
                tracing::trace!(item_id = %id, "stale or unchanged transcript row ignored");
                return;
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
        let fit = match self.transcript.thread(&thread_id) {
            Some(_) if is_loaded => Fit::Joins,
            Some(window) => window.fit(item.ordinal, &id),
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
                return;
            }
            Fit::Beyond => {
                let ordinal = item.ordinal;
                let mut window = ThreadWindow::from_rows([(id, item)]);
                window.set_stale(true);
                let replaced =
                    Arc::make_mut(&mut self.transcript).insert_thread(&thread_id, Arc::new(window));
                tracing::debug!(%thread_id, ordinal, rows_dropped = replaced.map_or(0, |window| window.len()), "transcript window starts at a live row");
                self.sync_threads_with_older(&thread_id);
            }
        }
        self.follow_window(&thread_id);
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

    /// Makes a listed page of one thread fit to install: a newer loaded row stands in for its listed copy.
    pub(in crate::store) fn admit_page(
        &mut self,
        thread_id: &str,
        rows: Vec<v1::TranscriptItem>,
        info: Option<v1::PageInfo>,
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
            let held = self
                .transcript
                .held(&id)
                .map(|(owner, held)| (owner.to_owned(), Arc::clone(held)));
            let item = match held {
                Some((owner, _)) if owner != thread_id => {
                    tracing::warn!(item_id = %id, from = %owner, to = %thread_id, "transcript row changed threads");
                    self.drop_row(&owner, &id);
                    Arc::new(item)
                }
                Some((_, held)) if rrev(&held.r#ref) > rrev(&item.r#ref) => {
                    tracing::debug!(%thread_id, item_id = %id, "listed transcript row is older than the loaded one");
                    held
                }
                _ => Arc::new(item),
            };
            admitted.push((Arc::new(id), item));
        }
        Page::new(admitted, info)
    }

    /// Marks every window another epoch's page confirmed; returns how many.
    pub(in crate::store) fn outdate_windows(&mut self, epoch: &Arc<str>, generation: u64) -> usize {
        let outdated: Vec<String> = self
            .transcript
            .threads()
            .filter(|(_, window)| {
                !window.is_provisional() && window.coverage().epoch.as_ref() != Some(epoch)
            })
            .map(|(thread_id, _)| thread_id.to_owned())
            .collect();
        if outdated.is_empty() {
            return 0;
        }
        let transcript = Arc::make_mut(&mut self.transcript);
        for thread_id in &outdated {
            transcript.change_thread(thread_id, |window| {
                let has_more = window.older().has_more;
                *window.older_mut() = OlderState {
                    has_more,
                    ..OlderState::default()
                };
                window.set_stale(true);
                let epoch = window.coverage().epoch.clone();
                window.set_coverage(Coverage { epoch, generation });
            });
        }
        outdated.len()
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
