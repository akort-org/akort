//! Which transcript row carries the message a request of ours sent.

use std::collections::VecDeque;
use std::sync::Arc;

use super::bounded::rid;
use super::{State, StoreSnapshot};
use crate::v1;
use crate::v1::event::Change;
use crate::v1::transcript_item::Body;

/// Requests kept; for an evicted one a reader falls back to `receipts[id].result`.
const MAX_REQUEST_ROWS: usize = 256;

/// The transcript row of each recent request, whether or not that row is loaded.
///
/// Only the live event names the request, so rows that arrive in a page are not in here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestRows {
    /// Request id and row id, oldest first.
    rows: VecDeque<(Arc<str>, Arc<str>)>,
    /// The stream epoch the rows were seen in.
    epoch: Option<Arc<str>>,
}

impl RequestRows {
    /// The transcript item id of the owner's message sent with this request id.
    pub fn get(&self, request_id: &str) -> Option<&str> {
        let (_, item_id) = self.rows.iter().rev().find(|(id, _)| **id == *request_id)?;
        Some(item_id)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The stream epoch the store follows; `None` until a host names one.
    pub(super) fn epoch(&self) -> Option<&Arc<str>> {
        self.epoch.as_ref()
    }

    fn insert(&mut self, request_id: &str, item_id: &str) {
        self.rows
            .push_back((Arc::from(request_id), Arc::from(item_id)));
        while self.rows.len() > MAX_REQUEST_ROWS {
            if let Some((request_id, item_id)) = self.rows.pop_front() {
                tracing::debug!(%request_id, %item_id, "request row evicted; its receipt still names the row");
            }
        }
    }
}

/// For fixtures; a repeated request keeps its first row, as live rows do.
impl FromIterator<(String, String)> for RequestRows {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(entries: I) -> Self {
        let mut rows = Self::default();
        for (request_id, item_id) in entries {
            if rows.get(&request_id).is_none() {
                rows.insert(&request_id, &item_id);
            }
        }
        rows
    }
}

/// The request and row ids of an event that shows the owner's own message.
pub(super) fn request_row(request_id: Option<&str>, change: &Change) -> Option<(String, String)> {
    let (Some(request_id), Change::TranscriptItem(item)) = (request_id, change) else {
        return None;
    };
    let Some(Body::Text(text)) = &item.body else {
        return None;
    };
    let is_owner = match text.author_role {
        Some(role) => role == v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32,
        None => text.author_id == crate::identity::DEFAULT_OWNER_ACTOR,
    };
    let item_id = rid(&item.r#ref);
    (is_owner && !request_id.is_empty() && !item_id.is_empty())
        .then(|| (request_id.to_owned(), item_id.to_owned()))
}

impl StoreSnapshot {
    pub(super) fn note_request_row(&mut self, request_id: &str, item_id: &str) {
        match self.request_rows.get(request_id) {
            Some(first) if first != item_id => {
                tracing::debug!(%request_id, %item_id, %first, "another row of one request ignored");
            }
            Some(_) => {}
            None => Arc::make_mut(&mut self.request_rows).insert(request_id, item_id),
        }
    }

    pub(super) fn forget_request_row(&mut self, item_id: &str) {
        if self
            .request_rows
            .rows
            .iter()
            .any(|(_, id)| **id == *item_id)
        {
            Arc::make_mut(&mut self.request_rows)
                .rows
                .retain(|(_, id)| **id != *item_id);
        }
    }
}

impl State {
    /// Follows the stream epoch: a new one ends the request rows, older-page tokens and loads of the last.
    ///
    /// Returns whether it changed, and with it every window went stale.
    pub(super) fn sync_transcript_epoch(&mut self) -> bool {
        let Some(epoch) = self.table.epoch() else {
            return false;
        };
        let known = self.view.request_rows.epoch.clone();
        if known.as_deref() == Some(epoch) {
            return false;
        }
        let epoch: Arc<str> = Arc::from(epoch);
        let request_rows = Arc::make_mut(&mut self.view.request_rows);
        request_rows.epoch = Some(Arc::clone(&epoch));
        let Some(ended) = known else {
            return false;
        };
        let dropped = request_rows.rows.len();
        request_rows.rows.clear();
        self.end_reads();
        self.page_reads.forget_changes();
        let generation = self.begin_refresh();
        let windows = self.view.outdate_windows(&ended, generation);
        self.prefetch.begin_round();
        tracing::info!(%epoch, request_rows = dropped, windows, "stream epoch changed; transcript windows wait for a new page");
        true
    }
}
