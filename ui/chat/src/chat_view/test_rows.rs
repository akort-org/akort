//! A thread for tests, edited the way a store edits it.

use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::{ThreadWindow, Transcripts};
use akort_proto::live_row_id;

use crate::v1::{self, transcript_item::Body};

pub(crate) const THREAD: &str = "thread-under-test";

/// A small reproducible generator; no test needs better randomness.
pub(crate) struct Random(u64);

impl Random {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    /// A number below `end`.
    pub(crate) fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).expect("31 bits fit") % end.max(1)
    }

    pub(crate) fn one_in(&mut self, odds: usize) -> bool {
        self.below(odds) == 0
    }
}

pub(crate) fn text(body: &str) -> v1::TranscriptItem {
    v1::TranscriptItem {
        body: Some(Body::Text(v1::TextSegment {
            text: body.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Message ids are `m-<ordinal>`; a new thread starts in the middle, so there is room for older ones.
pub(crate) struct TestThread {
    pub(crate) transcripts: Arc<Transcripts>,
    pub(crate) ordinals: VecDeque<u64>,
    /// The ID of the message at an ordinal.
    pub(crate) name: fn(u64) -> String,
}

pub(crate) fn id(ordinal: u64) -> String {
    format!("m-{ordinal:07}")
}

/// Messages before the first one of a new thread, when all are rows of one reply.
pub(crate) const REPLY_ROWS_BEFORE: u64 = 99;

/// The ID of a row of one reply, whose first row is [`REPLY_ROWS_BEFORE`] messages before a new thread.
pub(crate) fn reply_id(ordinal: u64) -> String {
    live_row_id("a", ordinal + REPLY_ROWS_BEFORE + 1 - 1_000_000)
}

impl TestThread {
    /// An empty thread that gets the rows of one reply, from the middle on.
    pub(crate) fn of_reply() -> Self {
        Self {
            name: reply_id,
            ..Self::new(0)
        }
    }

    pub(crate) fn new(count: usize) -> Self {
        let mut thread = Self {
            transcripts: Arc::default(),
            ordinals: VecDeque::new(),
            name: id,
        };
        thread.append(count, |ordinal| text(&format!("Message {ordinal}")));
        thread
    }

    /// Builds the thread at once, which one insert per message is too slow for.
    pub(crate) fn filled(count: usize, mut item: impl FnMut(usize) -> v1::TranscriptItem) -> Self {
        let first = 1_000_000;
        let ordinals: VecDeque<u64> = (first..).take(count).collect();
        let rows = ordinals.iter().enumerate().map(|(index, ordinal)| {
            let row = v1::TranscriptItem {
                thread_id: THREAD.to_owned(),
                ordinal: *ordinal,
                ..item(index)
            };
            (id(*ordinal), row)
        });
        Self {
            transcripts: Arc::new(rows.collect()),
            ordinals,
            name: id,
        }
    }

    pub(crate) fn window(&self) -> Arc<ThreadWindow> {
        let window = self.transcripts.thread(THREAD);
        window.map(Arc::clone).unwrap_or_default()
    }

    pub(crate) fn put(&mut self, ordinal: u64, mut item: v1::TranscriptItem) {
        item.thread_id = THREAD.to_owned();
        item.ordinal = ordinal;
        Arc::make_mut(&mut self.transcripts).insert((self.name)(ordinal), item);
    }

    pub(crate) fn append(&mut self, count: usize, mut item: impl FnMut(u64) -> v1::TranscriptItem) {
        for _ in 0..count {
            let ordinal = self.ordinals.back().map_or(1_000_000, |last| last + 1);
            self.put(ordinal, item(ordinal));
            self.ordinals.push_back(ordinal);
        }
    }

    pub(crate) fn prepend(
        &mut self,
        count: usize,
        mut item: impl FnMut(u64) -> v1::TranscriptItem,
    ) {
        for _ in 0..count {
            let ordinal = self.ordinals.front().map_or(1_000_000, |first| first - 1);
            self.put(ordinal, item(ordinal));
            self.ordinals.push_front(ordinal);
        }
    }

    pub(crate) fn trim(&mut self, count: usize) {
        for ordinal in self.ordinals.drain(..count) {
            Arc::make_mut(&mut self.transcripts).remove(&(self.name)(ordinal));
        }
    }

    pub(crate) fn remove(&mut self, index: usize) {
        if let Some(ordinal) = self.ordinals.remove(index) {
            Arc::make_mut(&mut self.transcripts).remove(&(self.name)(ordinal));
        }
    }
}
