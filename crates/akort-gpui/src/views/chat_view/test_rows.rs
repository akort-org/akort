//! A thread for tests, edited the way a store edits it.

use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::{ThreadWindow, Transcripts};

use crate::v1::{self, transcript_item::Body};

pub(in crate::views) const THREAD: &str = "thread-under-test";

/// A small reproducible generator; no test needs better randomness.
pub(in crate::views) struct Random(u64);

impl Random {
    pub(in crate::views) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    /// A number below `end`.
    pub(in crate::views) fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).expect("31 bits fit") % end.max(1)
    }

    pub(in crate::views) fn one_in(&mut self, odds: usize) -> bool {
        self.below(odds) == 0
    }
}

pub(in crate::views) fn text(body: &str) -> v1::TranscriptItem {
    v1::TranscriptItem {
        body: Some(Body::Text(v1::TextSegment {
            text: body.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Message ids are `m-<ordinal>`; a new thread starts in the middle, so there is room for older ones.
pub(in crate::views) struct TestThread {
    pub(in crate::views) transcripts: Arc<Transcripts>,
    pub(in crate::views) ordinals: VecDeque<u64>,
}

pub(in crate::views) fn id(ordinal: u64) -> String {
    format!("m-{ordinal:07}")
}

impl TestThread {
    pub(in crate::views) fn new(count: usize) -> Self {
        let mut thread = Self {
            transcripts: Arc::default(),
            ordinals: VecDeque::new(),
        };
        thread.append(count, |ordinal| text(&format!("Message {ordinal}")));
        thread
    }

    /// Builds the thread at once, which one insert per message is too slow for.
    pub(in crate::views) fn filled(
        count: usize,
        mut item: impl FnMut(usize) -> v1::TranscriptItem,
    ) -> Self {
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
        }
    }

    pub(in crate::views) fn window(&self) -> Arc<ThreadWindow> {
        let window = self.transcripts.thread(THREAD);
        window.map(Arc::clone).unwrap_or_default()
    }

    pub(in crate::views) fn put(&mut self, ordinal: u64, mut item: v1::TranscriptItem) {
        item.thread_id = THREAD.to_owned();
        item.ordinal = ordinal;
        Arc::make_mut(&mut self.transcripts).insert(id(ordinal), item);
    }

    pub(in crate::views) fn append(
        &mut self,
        count: usize,
        mut item: impl FnMut(u64) -> v1::TranscriptItem,
    ) {
        for _ in 0..count {
            let ordinal = self.ordinals.back().map_or(1_000_000, |last| last + 1);
            self.put(ordinal, item(ordinal));
            self.ordinals.push_back(ordinal);
        }
    }

    pub(in crate::views) fn prepend(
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

    pub(in crate::views) fn trim(&mut self, count: usize) {
        for ordinal in self.ordinals.drain(..count) {
            Arc::make_mut(&mut self.transcripts).remove(&id(ordinal));
        }
    }

    pub(in crate::views) fn remove(&mut self, index: usize) {
        if let Some(ordinal) = self.ordinals.remove(index) {
            Arc::make_mut(&mut self.transcripts).remove(&id(ordinal));
        }
    }
}
