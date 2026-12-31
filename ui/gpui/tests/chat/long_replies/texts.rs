//! Replies in rows, cut where the daemon cuts them.

use std::sync::LazyLock;

use akort_gpui::v1::{self, transcript_item::Body};
use akort_proto::live_row_id;

const ROW: usize = 8 * 1_024;
pub const SENTENCE: &str = "The same sentence stands twice in this reply.";

/// Plain messages before the reply of [`BEHIND`].
pub const OLDER: u64 = 40;
/// Rows of the reply that comes after [`OLDER`] messages.
pub const ROWS: u64 = 70;
/// Plain messages after the reply of [`quoted_far_above`].
pub const LATER: u64 = 60;

/// Code over three rows, between two paragraphs.
pub static CODE: LazyLock<String> = LazyLock::new(|| {
    let (code, end) = (code_lines(), "\n\nAfter the code.");
    format!("Before the code.\n\n```rust\n{code}\n```{end}")
});

pub fn code_lines() -> String {
    let lines = (0..600).map(|ix| format!("let value_{ix:04} = compute({ix:04});"));
    lines.collect::<Vec<_>>().join("\n")
}

static WORDS: LazyLock<String> = LazyLock::new(|| {
    let paragraph =
        |ix: usize| format!("Paragraph {ix:05} {}\n\n", "has **some** words ".repeat(8));
    let mut doc: String = (0..5_000).map(paragraph).collect();
    doc.truncate((ROWS as usize - 1) * ROW + 5_000);
    doc
});

/// Has [`SENTENCE`] in the middle of its first row and over the end of it, behind marks, a link and a quote sign.
pub static TWICE: LazyLock<String> = LazyLock::new(|| {
    let filler = |bytes: usize| "Some filler.\r\n\r\n".repeat(bytes / 16);
    let mut doc = filler(4_000) + SENTENCE + "\r\n\r\n";
    let last = "> With **bold** words and [a link](https://a.b/c)\r\n> ";
    // The row ends inside the sentence.
    let room = ROW - doc.len() - last.len() - 12;
    doc.push_str(&filler(room - 16));
    let rest = ROW - doc.len() - last.len() - 12;
    doc.push_str(&"x".repeat(rest - 4));
    doc.push_str("\r\n\r\n");
    doc.push_str(last);
    doc.push_str(SENTENCE);
    doc.push_str("\r\n\r\n");
    doc.push_str(&filler(2 * ROW));
    doc
});

/// The bytes of row `n`, counted from 1.
pub fn row_of(doc: &str, n: u64) -> &str {
    let start = (usize::try_from(n).unwrap() - 1) * ROW;
    &doc[start..doc.len().min(start + ROW)]
}

pub fn rows_in(doc: &str) -> u64 {
    doc.len().div_ceil(ROW) as u64
}

pub fn item(thread_id: &str, ordinal: u64, id: String, text: &str) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript_item".to_owned(),
            id,
            revision: 1,
            ..Default::default()
        }),
        thread_id: thread_id.to_owned(),
        ordinal,
        body: Some(Body::Text(v1::TextSegment {
            text: text.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Row `n` of the only reply of a thread.
pub fn reply_row(thread_id: &str, ordinal: u64, n: u64, doc: &str) -> v1::TranscriptItem {
    item(
        thread_id,
        ordinal,
        live_row_id(thread_id, n),
        row_of(doc, n),
    )
}

fn plain(thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    let text = format!("Message {ordinal}");
    item(
        thread_id,
        ordinal,
        format!("plain-{thread_id}-{ordinal}"),
        &text,
    )
}

pub fn code(thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    reply_row(thread_id, ordinal, ordinal, &CODE)
}

pub fn twice(thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    reply_row(thread_id, ordinal, ordinal, &TWICE)
}

/// [`TWICE`], and [`LATER`] messages after it.
pub fn quoted_far_above(thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    if ordinal > rows_in(&TWICE) {
        return plain(thread_id, ordinal);
    }
    twice(thread_id, ordinal)
}

/// [`OLDER`] messages, and a reply of [`ROWS`] rows after them.
pub fn behind_older(thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    match ordinal.checked_sub(OLDER).filter(|n| *n > 0) {
        Some(n) => reply_row(thread_id, ordinal, n, &WORDS),
        None => plain(thread_id, ordinal),
    }
}
