//! The newest page of a thread, installed as one unit.

use std::sync::Arc;

use super::load::scope_of;
use super::{State, StoreSnapshot};
use crate::sync::InterestSpec;
use crate::transcripts::{Coverage, Page};
use crate::v1;

/// The newest page of one whole thread.
#[derive(Debug)]
pub(super) struct TranscriptTail {
    thread_id: String,
    rows: Vec<v1::TranscriptItem>,
    page: Option<v1::PageInfo>,
}

impl TranscriptTail {
    /// Gives the rows back unless the interest shows one whole thread.
    pub(super) fn of(
        spec: &InterestSpec,
        rows: Vec<v1::TranscriptItem>,
        mut page: Option<v1::PageInfo>,
    ) -> Result<Self, Vec<v1::TranscriptItem>> {
        let Some(thread_id) = scope_of(spec.target.thread_id.as_deref()) else {
            return Err(rows);
        };
        if !spec.filter.is_empty() {
            return Err(rows);
        }
        // The host binds a token to the project in the target, which an older page does not name.
        if let Some(page) = &mut page
            && scope_of(spec.target.project_id.as_deref()).is_some()
        {
            page.next_page_token.clear();
        }
        Ok(Self {
            thread_id,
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
        let page = self.view.admit_page(&thread_id, rows, page);
        let coverage = Coverage {
            epoch: self.table.epoch().map(Arc::from),
            generation: self.begin_refresh(),
        };
        self.view.install_newest_page(&thread_id, page, coverage);
    }
}

impl StoreSnapshot {
    /// Merges the page into the window it meets, or starts the window over: a window never keeps a gap.
    fn install_newest_page(&mut self, thread_id: &str, page: Page, coverage: Coverage) {
        let transcript = Arc::make_mut(&mut self.transcript);
        if transcript.thread(thread_id).is_none() {
            transcript.insert_thread(thread_id, Arc::default());
        }
        transcript.change_thread(thread_id, |window| {
            let mut generation = coverage.generation;
            if !page.has_more || window.meets(&page) {
                let merged = window.merge_newest(page);
                if merged.removed > 0 {
                    tracing::info!(%thread_id, rows_removed = merged.removed, "loaded messages are gone from the host's newest page");
                }
                let held = window.coverage().generation;
                if held > 0 && !merged.edge_moved {
                    generation = held;
                }
            } else {
                let rows_dropped = window.len();
                window.replace_with(page);
                tracing::info!(%thread_id, rows_dropped, rows = window.len(), "newest page does not reach the loaded messages; window replaced");
            }
            window.set_stale(false);
            window.set_coverage(Coverage {
                epoch: coverage.epoch,
                generation,
            });
        });
        self.sync_threads_with_older(thread_id);
        self.follow_window(thread_id);
    }
}
