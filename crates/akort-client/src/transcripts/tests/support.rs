//! Fixtures and a naive reading of the same data to check the windows against.

use std::sync::Arc;

use prost_types::Timestamp;

use crate::transcripts::{ThreadWindow, WindowDiff};
use crate::v1::{HandoffNotice, TextSegment, ToolSummary, TranscriptItem, transcript_item::Body};

pub(super) type IdRow = (Arc<String>, Arc<TranscriptItem>);

/// SplitMix64: enough randomness for a model test, the same on every run.
pub(super) struct Prng(pub(super) u64);

impl Prng {
    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(super) fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
}

pub(super) fn text(thread_id: &str, ordinal: u64, body: &str) -> TranscriptItem {
    TranscriptItem {
        thread_id: thread_id.to_owned(),
        ordinal,
        body: Some(Body::Text(TextSegment {
            text: body.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// A row with a random body, time and turn, any of which may be missing.
pub(super) fn random_item(rng: &mut Prng, thread_id: &str, ordinal: u64) -> TranscriptItem {
    let mut item = text(thread_id, ordinal, &"x".repeat(rng.below(40)));
    match rng.below(6) {
        0 => {
            item.body = Some(Body::Tool(ToolSummary {
                tool_key: "tool".to_owned(),
                summary: "y".repeat(rng.below(3)),
                ..Default::default()
            }));
        }
        1 => {
            item.body = Some(Body::Handoff(HandoffNotice {
                to_account_key: "z".repeat(rng.below(3)),
                ..Default::default()
            }));
        }
        2 => item.body = None,
        _ => {}
    }
    if rng.below(4) > 0 {
        item.occurred_at = Some(Timestamp {
            seconds: rng.below(1000) as i64,
            nanos: rng.below(5) as i32,
        });
    }
    if rng.below(3) == 0 {
        item.turn_id = format!("turn-{}", rng.below(50));
    }
    item
}

pub(super) fn row(id: &str, item: TranscriptItem) -> IdRow {
    (Arc::new(id.to_owned()), Arc::new(item))
}

/// Rows `item-<ordinal>` of one thread.
pub(super) fn rows(ordinals: std::ops::Range<u64>) -> Vec<IdRow> {
    ordinals
        .map(|ordinal| row(&format!("item-{ordinal}"), text("t", ordinal, "text")))
        .collect()
}

pub(super) fn listed(window: &ThreadWindow) -> Vec<IdRow> {
    window
        .entries()
        .map(|(id, row)| (Arc::clone(id), Arc::clone(row)))
        .collect()
}

pub(super) fn same_rows(a: &[IdRow], b: &[IdRow]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.0 == b.0 && Arc::ptr_eq(&a.1, &b.1))
}

/// Applies a diff the documented way, as a list widget would.
pub(super) fn replay(diff: &WindowDiff, old: &[IdRow], new: &[IdRow]) -> Vec<IdRow> {
    let WindowDiff::Delta {
        trimmed_front,
        prepended,
        appended,
        changed,
    } = diff
    else {
        return new.to_vec();
    };
    let mut list = old.to_vec();
    list.drain(..trimmed_front);
    list.splice(..0, new[..*prepended].iter().cloned());
    list.extend_from_slice(&new[new.len() - appended..]);
    for range in changed {
        assert!(range.start < range.end, "no empty range");
        for ix in range.clone() {
            assert!(
                !Arc::ptr_eq(&list[ix].1, &new[ix].1),
                "row {ix} is unchanged"
            );
            list[ix] = new[ix].clone();
        }
    }
    assert!(
        changed.windows(2).all(|pair| pair[0].end < pair[1].start),
        "ranges are sorted and coalesced: {changed:?}"
    );
    list
}
