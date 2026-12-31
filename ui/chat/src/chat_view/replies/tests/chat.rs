//! A conversation whose window changes step by step.

use std::sync::Arc;

use akort_client::{ThreadWindow, Transcripts, WindowDiff};

use super::*;
use crate::chat_view::replies::counters::take_computed;
use crate::chat_view::test_rows::{THREAD, text};
use crate::v1::{self, transcript_item::Body};

#[derive(Default)]
pub(super) struct Chat {
    transcripts: Arc<Transcripts>,
    pub(super) window: Arc<ThreadWindow>,
    pub(super) replies: Replies,
}

/// What one change cost: the rows computed and the rows to measure.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Cost {
    pub(super) computed: usize,
    pub(super) measured: Vec<String>,
}

pub(super) fn id(n: usize) -> String {
    format!("transcript-a-{n}")
}

pub(super) fn ids(rows: impl IntoIterator<Item = usize>) -> Vec<String> {
    let mut ids: Vec<String> = rows.into_iter().map(id).collect();
    ids.sort();
    ids
}

pub(super) fn tool() -> v1::TranscriptItem {
    v1::TranscriptItem {
        body: Some(Body::Tool(v1::ToolSummary::default())),
        ..Default::default()
    }
}

impl Chat {
    pub(super) fn put_item(&mut self, ordinal: usize, id: String, item: v1::TranscriptItem) {
        let item = v1::TranscriptItem {
            thread_id: THREAD.to_owned(),
            ordinal: ordinal as u64,
            ..item
        };
        Arc::make_mut(&mut self.transcripts).insert(id, item);
    }

    /// Row `n` of the reply, which stands at ordinal `n`.
    pub(super) fn put(&mut self, n: usize, body: &str) {
        self.put_item(n, id(n), text(body));
    }

    pub(super) fn remove(&mut self, id: &str) {
        Arc::make_mut(&mut self.transcripts).remove(id);
    }

    pub(super) fn sync(&mut self) -> Cost {
        let window = self.transcripts.thread(THREAD);
        let window = window.map(Arc::clone).unwrap_or_default();
        let diff = window.diff(&self.window);
        take_computed();
        let mut measured = self.replies.update(&self.window, &window, &diff);
        let computed = take_computed();
        measured.sort();
        self.window = window;
        Cost { computed, measured }
    }

    /// The replies of the same window, computed at once.
    pub(super) fn fresh(&self) -> Replies {
        let mut fresh = Replies::default();
        fresh.update(&ThreadWindow::default(), &self.window, &WindowDiff::Reset);
        fresh
    }

    pub(super) fn assert_fresh(&self, name: &str) {
        let fresh = self.fresh();
        assert!(self.replies.rows == fresh.rows, "{name}: rows differ");
        assert!(self.replies.pictures == fresh.pictures, "{name}: pictures");
        assert_eq!(self.replies.lacking, fresh.lacking, "{name}");
    }

    pub(super) fn is_known(&self, n: usize) -> bool {
        matches!(self.replies.part(&id(n)), Some(Part::Known { .. }))
    }
}

/// A conversation that holds `rows` of the reply `texts`, whose first text is row 1.
pub(super) fn chat_of(texts: &[&str], rows: std::ops::RangeInclusive<usize>) -> Chat {
    let mut chat = Chat::default();
    rows.for_each(|n| chat.put(n, texts[n - 1]));
    chat.sync();
    chat
}
