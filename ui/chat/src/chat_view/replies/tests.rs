//! Replies cut into rows: how rows read together, how they follow the window, and what a quote points at.

mod bounds;
mod chat;
mod follow;
mod generate;
mod joined;
mod pictures;
mod quotes;

use super::cut::MAX_MOVED;
use super::step::{HandsOn, Row, step};
use super::{Part, Replies};
use crate::agent_chat::rich_text::Carry;

/// As the daemon cuts them.
const ROW: usize = 8 * 1_024;

/// `doc` in rows of at most [`ROW`] bytes, none of which ends inside a character.
fn split(doc: &str) -> Vec<&str> {
    split_at(doc, ROW)
}

fn split_at(doc: &str, row: usize) -> Vec<&str> {
    let mut rest = doc;
    let mut texts = Vec::new();
    while !rest.is_empty() {
        let (text, after) = rest.split_at(rest.floor_char_boundary(row));
        texts.push(text);
        rest = after;
    }
    texts
}

/// Rows of one reply, each computed from the one before it.
fn compute(texts: &[&str]) -> Vec<Row> {
    let mut received = HandsOn::default();
    let rows = texts.iter().enumerate().map(|(ix, text)| {
        let id = format!("transcript-a-{}", ix + 1);
        let row = step(
            std::mem::take(&mut received),
            &id,
            text,
            ix + 1 < texts.len(),
        );
        received = row.hands_on().expect("a computed row is known");
        row
    });
    rows.collect()
}

fn known(row: &Row) -> (&Carry, &str, usize) {
    let Part::Known {
        carry_in,
        moved_in,
        cut,
        ..
    } = &row.part
    else {
        panic!("the row is not known");
    };
    (carry_in, &moved_in.text, *cut)
}

fn shown(row: &Row, text: &str) -> String {
    let (_, moved, cut) = known(row);
    [moved, &text[..cut]].concat()
}

/// Every byte is shown once and at most [`MAX_MOVED`] of them in the next row.
fn assert_bytes(name: &str, doc: &str, texts: &[&str], rows: &[Row]) {
    let all: String = rows
        .iter()
        .zip(texts)
        .map(|(row, text)| shown(row, text))
        .collect();
    assert!(all == doc, "{name}: bytes are missing or doubled");
    for (ix, row) in rows.iter().enumerate() {
        let moved = known(row).1.len();
        assert!(moved <= MAX_MOVED, "{name}: row {ix} got {moved} bytes");
    }
}
