//! Where a row ends when the next one is loaded: its unfinished end moves on.

use std::mem::discriminant;

use akort_ui_kit::markdown::{Line, MarkPlaces, mark_places};
use gpui::SharedString;

use crate::agent_chat::rich_text::{
    After, Carry, Reading, RichBlock, RichPart, SeenLine, may_begin_pair, read_text,
};

/// At most this many bytes of a row are shown in the next one.
pub(super) const MAX_MOVED: usize = 2_048;

/// The marks of one block of prose.
struct Marks {
    start: usize,
    places: MarkPlaces,
}

struct Row<'a> {
    whole: &'a str,
    /// The first place that may be a cut.
    first: usize,
    reading: Reading<'a>,
    marks: Vec<Marks>,
    /// The start of the last complete line that ended a block or began one.
    last_change: usize,
}

/// The place in `text` where the row ends that shows `moved` and then `text`.
pub(super) fn cut(moved: &str, carry: &Carry, text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let whole = [moved, text].concat();
    let first = moved.len() + text.len().saturating_sub(MAX_MOVED).max(1);
    let reading = read_text(&whole, carry, &SharedString::default(), true);
    let is_near = |part: &&RichPart| part.source.end >= first;
    let marks = reading.parts.iter().filter(is_near).filter_map(marks_of);
    let changes = reading.lines.iter();
    let last_change = changes
        .filter(|seen| seen.has_line_end && seen.is_change)
        .map(|seen| seen.line.start)
        .max();
    let row = Row {
        whole: &whole,
        first,
        marks: marks.collect(),
        last_change: last_change.unwrap_or(0),
        reading,
    };
    row.cut() - moved.len()
}

fn marks_of(part: &RichPart) -> Option<Marks> {
    let text = match &part.block {
        RichBlock::Paragraph(text) | RichBlock::Item { text, .. } | RichBlock::Quote(text) => text,
        _ => return None,
    };
    Some(Marks {
        start: part.source.start,
        places: mark_places(text),
    })
}

fn is_blank(seen: &SeenLine<'_>) -> bool {
    seen.line.text.trim().is_empty()
}

/// Whether a line is the same kind of line when it ends at `at`: `--- a` is text, and `--- ` alone a rule.
fn reads_alike(line: Line<'_>, at: usize) -> bool {
    let before = line.slice(0..at - line.start);
    discriminant(&before.kind()) == discriminant(&line.kind())
        && before.fence().is_some() == line.fence().is_some()
}

impl<'a> Row<'a> {
    fn cut(&self) -> usize {
        let seen = &self.reading.lines;
        let end = |ix: usize| seen[ix].end;
        let last_break = || self.breaks().next().map(end);
        let last_resort = || {
            // A `\r` at the very end always moves along.
            let is_open_end = self.whole.ends_with('\r');
            self.whole.len() - usize::from(is_open_end)
        };
        if self.reading.open.is_verbatim() {
            let whole_pair = self.breaks().find(|ix| self.keeps_pair(*ix));
            let found = whole_pair.map(end).or_else(last_break);
            return found
                .or_else(|| self.last_space())
                .unwrap_or_else(last_resort);
        }
        let blank = self.breaks().find(|ix| is_blank(&seen[*ix]));
        let is_clean = |ix: &usize| self.keeps_pair(*ix) && self.splits_no_mark(*ix, end(*ix));
        let line = blank.or_else(|| self.breaks().find(is_clean));
        let space = || self.spaces().find(|(ix, at)| self.splits_no_mark(*ix, *at));
        line.map(end)
            .or_else(|| space().map(|(_, at)| at))
            .or_else(last_break)
            .or_else(|| self.last_space())
            .unwrap_or_else(last_resort)
    }

    /// The lines behind which the row may end, last first.
    fn breaks(&self) -> impl Iterator<Item = usize> + '_ {
        // The `\n` of a `\r` at the very end may begin the next row.
        let open_end = self.whole.ends_with('\r').then_some(self.whole.len());
        let lines = self.reading.lines.iter().enumerate().rev();
        let near = lines.take_while(move |(_, seen)| seen.end >= self.first);
        let breaks = near.filter(move |(_, seen)| seen.has_line_end && Some(seen.end) != open_end);
        breaks.map(|(ix, _)| ix)
    }

    fn last_space(&self) -> Option<usize> {
        self.spaces().next().map(|(_, at)| at)
    }

    /// The places behind a space, last first, with their lines. The indentation of a line has none.
    fn spaces(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let lines = self.reading.lines.iter().enumerate().rev();
        let near = lines.take_while(move |(_, seen)| seen.end >= self.first);
        near.flat_map(move |(ix, seen)| {
            let line: Line<'a> = seen.line;
            let words = line.trim_start().start;
            let from = words.max(self.first.saturating_sub(1));
            let to = line.start + line.text.len();
            let bytes = self.whole.as_bytes();
            let places = (from..to).rev().filter(move |at| bytes[*at] == b' ');
            let places = places.map(|at| at + 1);
            let places = places.filter(move |at| reads_alike(line, *at));
            places.map(move |at| (ix, at))
        })
    }

    /// Whether the line and the one behind it surely do not begin a table or a diff together.
    fn keeps_pair(&self, ix: usize) -> bool {
        let lines = &self.reading.lines;
        if lines[ix].after == After::Verbatim {
            return true;
        }
        let end = Line {
            text: "",
            start: self.whole.len(),
        };
        let next = lines.get(ix + 1);
        let under = next.map_or(end, |next| next.line);
        let is_cut_off = next.is_none_or(|next| !next.has_line_end);
        !may_begin_pair(lines[ix].line, under, is_cut_off)
    }

    /// Whether no inline mark is open at `at`; one without a partner in this row counts as open.
    fn splits_no_mark(&self, ix: usize, at: usize) -> bool {
        if self.reading.lines[ix].after != After::Prose {
            return true;
        }
        let after = self.marks.partition_point(|marks| marks.start <= at);
        let Some(Marks { start, places }) = after.checked_sub(1).map(|ix| &self.marks[ix]) else {
            return true;
        };
        let is_ended = self.last_change > *start;
        let is_inside = places
            .closed
            .iter()
            .any(|mark| mark.start < at && at < mark.end);
        !is_inside && (is_ended || places.open.is_none_or(|open| open >= at))
    }
}
