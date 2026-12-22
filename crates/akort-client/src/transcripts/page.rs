//! How a page of messages, or one new message, joins the window of its thread.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::older::{OlderState, PageToken};
use super::window::ThreadWindow;
use crate::v1::{PageInfo, TranscriptItem};

type IdRow = (Arc<String>, Arc<TranscriptItem>);
type Key = (u64, Arc<String>);

/// One page of a thread in row order, with what the host said about the messages before it.
#[derive(Clone, Debug)]
pub(crate) struct Page {
    rows: Vec<IdRow>,
    pub(crate) has_more: bool,
    pub(crate) token: Option<PageToken>,
    /// All messages of the thread, when the host counts them.
    total: Option<u64>,
}

impl Page {
    pub(crate) fn new(mut rows: Vec<IdRow>, info: Option<PageInfo>) -> Self {
        rows.sort_by(|(a, x), (b, y)| (x.ordinal, a).cmp(&(y.ordinal, b)));
        let info = info.unwrap_or_default();
        Self {
            rows,
            has_more: info.has_more,
            token: (info.has_more && !info.next_page_token.is_empty())
                .then_some(PageToken(info.next_page_token)),
            total: info.total_count_hint,
        }
    }

    fn first(&self) -> Option<Key> {
        self.rows.first().map(key)
    }

    fn last(&self) -> Option<Key> {
        self.rows.last().map(key)
    }
}

fn key((id, item): &IdRow) -> Key {
    (item.ordinal, Arc::clone(id))
}

/// What taking in the newest page did to a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NewestMerge {
    /// Rows the page no longer has.
    pub(crate) removed: usize,
    /// The window starts at another row than before, or is known to start at the first message.
    pub(crate) edge_moved: bool,
}

/// Where a row that is not loaded belongs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fit {
    /// The window stays one run with the row in it.
    Joins,
    /// The row is older than the window.
    Before,
    /// Messages between the window and the row may be missing.
    Beyond,
}

impl ThreadWindow {
    /// The window holds rows that arrived live, and no page has confirmed what is around them.
    pub(crate) fn is_provisional(&self) -> bool {
        self.stale && self.coverage.generation == 0
    }

    /// Ordinals of a thread are dense, so a stale window that skips one has missed a message.
    pub(crate) fn fit(&self, ordinal: u64, id: &str) -> Fit {
        let (Some(oldest), Some(newest)) = (self.oldest_key(), self.newest_key()) else {
            return Fit::Joins;
        };
        if (ordinal, id) < oldest {
            let extends = self.is_provisional() && ordinal.saturating_add(1) >= oldest.0;
            return if extends { Fit::Joins } else { Fit::Before };
        }
        if self.stale && ordinal > newest.0.saturating_add(1) {
            return Fit::Beyond;
        }
        Fit::Joins
    }

    /// Whether the page's key range overlaps the window or touches it, so that both are one run.
    pub(crate) fn meets(&self, page: &Page) -> bool {
        let ends = (self.oldest_key(), self.newest_key());
        match (ends, page.first(), page.last()) {
            ((Some(oldest), Some(newest)), Some(first), Some(last)) => {
                last.0.saturating_add(1) >= oldest.0 && newest.0.saturating_add(1) >= first.0
            }
            _ => true,
        }
    }

    /// Takes in the newest page: it decides which rows exist in its range, and later rows stay.
    ///
    /// The page must meet the window or start at the first message.
    pub(crate) fn merge_newest(&mut self, page: Page) -> NewestMerge {
        let (first, last) = (page.first(), page.last());
        let edge = self.oldest();
        let was_provisional = self.is_provisional();
        let gone = self.missing_from(&page);
        if !gone.is_empty() {
            self.remove_all(gone.iter().map(|id| id.as_str()));
        }
        self.install(page.rows);

        let page_is_edge = match (&first, self.oldest_key()) {
            (Some((ordinal, id)), Some(oldest)) => (*ordinal, id.as_str()) <= oldest,
            _ => true,
        };
        let loaded = last.map_or(self.len(), |(ordinal, id)| {
            self.search((ordinal, &id))
                .map_or_else(|at| at, |at| at + 1)
        });
        let all_loaded = page.total.is_some_and(|total| loaded as u64 >= total);
        let is_known_short = page_is_edge || was_provisional || page.total.is_some();
        let has_more = page.has_more && !all_loaded && (is_known_short || self.older.has_more);
        let held = std::mem::take(&mut self.older);
        let is_same_edge = has_more && edge == self.oldest();
        let page_token = if page_is_edge {
            page.token
        } else {
            held.page_token.or(page.token)
        };
        self.older = OlderState {
            has_more,
            loading: held.loading && is_same_edge,
            error: held.error.filter(|_| is_same_edge),
            page_token: page_token.filter(|_| has_more),
        };
        NewestMerge {
            removed: gone.len(),
            edge_moved: !is_same_edge,
        }
    }

    /// Starts over from a page that leaves a gap to the window.
    pub(crate) fn replace_with(&mut self, page: Page) {
        self.replace_all(page.rows);
        self.older = OlderState {
            has_more: page.has_more,
            page_token: page.token,
            ..OlderState::default()
        };
    }

    /// Puts the page's older rows in front and returns how many; rows already covered stay as they are.
    pub(crate) fn merge_older(&mut self, page: Page) -> usize {
        let edge = self.oldest();
        let page_is_edge = match (page.first(), &edge) {
            (Some(first), Some(edge)) => first <= *edge,
            _ => true,
        };
        let older: Vec<IdRow> = page
            .rows
            .into_iter()
            .filter(|row| edge.as_ref().is_none_or(|edge| key(row) < *edge))
            .filter(|(id, _)| self.get(id).is_none())
            .collect();
        let added = older.len();
        if added > 0 {
            self.install(older);
        }
        if page_is_edge || !page.has_more {
            self.older.has_more = page.has_more;
            self.older.page_token = page.token;
        }
        added
    }

    fn oldest(&self) -> Option<Key> {
        let id = self.chunks.first()?.keys().first()?;
        Some((id.ordinal, Arc::clone(&id.id)))
    }

    /// Loaded rows inside the page's range that the page does not have.
    fn missing_from(&self, page: &Page) -> Vec<Arc<String>> {
        let Some((ordinal, id)) = page.last() else {
            return Vec::new();
        };
        let end = self
            .search((ordinal, &id))
            .map_or_else(|at| at, |at| at + 1);
        let start = match page.first().filter(|_| page.has_more) {
            Some((ordinal, id)) => self.search((ordinal, &id)).unwrap_or_else(|at| at),
            None => 0,
        };
        let listed: BTreeSet<&str> = page.rows.iter().map(|(id, _)| id.as_str()).collect();
        (start..end)
            .filter_map(|index| self.id_at(index))
            .filter(|id| !listed.contains(id.as_str()))
            .map(Arc::clone)
            .collect()
    }
}
