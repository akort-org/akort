// SPDX-License-Identifier: AGPL-3.0-only
//! The quotations and code spans of one line.

use std::collections::HashMap;
use std::ops::Range;

/// The quotations of the line last asked about. A scan in either direction asks line by line, so each
/// line is read once.
#[derive(Default)]
pub(super) struct Quotes {
    line: Range<usize>,
    first_mark: Option<usize>,
    /// In order and apart, from the opening mark to the closing one; read for the first tag behind a mark.
    spans: Option<Vec<(usize, usize)>>,
}

impl Quotes {
    /// True for a tag inside a quotation or code span: the text mentions it, and it is no markup.
    pub(super) fn hold(&mut self, bytes: &[u8], start: usize, end: usize) -> bool {
        if !self.line.contains(&start) {
            let is_break = |byte: &u8| *byte == b'\n';
            let from = bytes[..start].iter().rposition(is_break);
            let to = bytes[start..].iter().position(is_break);
            self.line = from.map_or(0, |at| at + 1)..to.map_or(bytes.len(), |at| start + at);
            let is_mark = |byte: &u8| matches!(byte, b'`' | b'"');
            let first = bytes[self.line.clone()].iter().position(is_mark);
            self.first_mark = first.map(|at| self.line.start + at);
            self.spans = None;
        }
        if self.first_mark.is_none_or(|mark| mark > start) {
            return false;
        }
        let line = self.line.clone();
        let spans = self.spans.get_or_insert_with(|| quotations(bytes, line));
        let after = spans.partition_point(|span| span.0 < start);
        after > 0 && spans[after - 1].1 >= end
    }
}

/// Pairs each mark with the next equal one, as Markdown does with runs of backticks; a mark without a
/// partner is plain text.
fn quotations(bytes: &[u8], line: Range<usize>) -> Vec<(usize, usize)> {
    let mut marks: Vec<(usize, usize)> = Vec::new();
    let mut at = line.start;
    while at < line.end {
        let length = match bytes[at] {
            b'`' => bytes[at..line.end]
                .iter()
                .take_while(|byte| **byte == b'`')
                .count(),
            b'"' => 1,
            _ => {
                at += 1;
                continue;
            }
        };
        marks.push((at, length));
        at += length;
    }
    let mut partners = vec![None; marks.len()];
    let mut later = HashMap::new();
    for (index, &(at, length)) in marks.iter().enumerate().rev() {
        partners[index] = later.insert((bytes[at], length), index);
    }
    let mut spans = Vec::new();
    let mut index = 0;
    while index < marks.len() {
        index = match partners[index] {
            Some(partner) => {
                spans.push((marks[index].0, marks[partner].0));
                partner + 1
            }
            None => index + 1,
        };
    }
    spans
}
