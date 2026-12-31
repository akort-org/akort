//! Text that knows which bytes of the source it was copied from.

use std::ops::{Deref, Range};

use gpui::SharedString;

/// A line of the source, or a part of one, without its line end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line<'a> {
    pub text: &'a str,
    /// The byte position of `text` in the source.
    pub start: usize,
}

impl Line<'_> {
    #[must_use]
    pub fn slice(self, range: Range<usize>) -> Self {
        Self {
            start: self.start + range.start,
            text: &self.text[range],
        }
    }

    #[must_use]
    pub fn trim_start(self) -> Self {
        let cut = self.text.len() - self.text.trim_start().len();
        self.slice(cut..self.text.len())
    }

    #[must_use]
    pub fn trim_end(self) -> Self {
        self.slice(0..self.text.trim_end().len())
    }

    #[must_use]
    pub fn trim(self) -> Self {
        self.trim_start().trim_end()
    }

    #[must_use]
    pub fn strip_prefix(self, prefix: char) -> Option<Self> {
        let rest = self.text.strip_prefix(prefix)?.len();
        Some(self.slice(self.text.len() - rest..self.text.len()))
    }

    #[must_use]
    pub fn strip_suffix(self, suffix: char) -> Option<Self> {
        let rest = self.text.strip_suffix(suffix)?.len();
        Some(self.slice(0..rest))
    }
}

/// The lines of `text`; `\r\n`, `\n` and a lone `\r` each end one.
pub fn lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let rest = text.get(at..).filter(|rest| !rest.is_empty())?;
        let end = rest.find(['\n', '\r']).unwrap_or(rest.len());
        let line = Line {
            text: &rest[..end],
            start: at,
        };
        let line_end = if rest[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
        at += end + line_end;
        Some(line)
    })
}

/// Where a stretch that was copied unchanged begins; it ends where the next one begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// The byte position in the shown text.
    pub shown: usize,
    /// The byte position in the source.
    pub source: usize,
}

/// Shown text with its [`Run`]s. A line break between two lines belongs to the first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceText {
    text: SharedString,
    runs: Vec<Run>,
}

impl SourceText {
    /// Lines copied unchanged, with `\n` between them.
    pub fn from_lines<'a>(lines: impl IntoIterator<Item = Line<'a>>) -> Self {
        let mut out = Builder::default();
        for (ix, line) in lines.into_iter().enumerate() {
            if ix > 0 {
                out.text.push('\n');
            }
            out.copy(line.text, line.start);
        }
        out.finish()
    }

    /// The text to draw; cheap to clone.
    pub fn shown(&self) -> &SharedString {
        &self.text
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    /// The source position of a byte of the shown text.
    pub fn source_of(&self, shown: usize) -> usize {
        let after = self.runs.partition_point(|run| run.shown <= shown);
        let run = after.checked_sub(1).map(|ix| self.runs[ix]);
        run.map_or(0, |run| run.source + (shown - run.shown))
    }

    /// The part of the source from the first shown byte to the last.
    pub fn source_range(&self) -> Range<usize> {
        let end = self
            .runs
            .last()
            .map_or(0, |run| run.source + (self.text.len() - run.shown));
        self.source_of(0)..end
    }
}

impl Deref for SourceText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl PartialEq<str> for SourceText {
    fn eq(&self, other: &str) -> bool {
        **self == *other
    }
}

impl From<Line<'_>> for SourceText {
    fn from(line: Line<'_>) -> Self {
        Self::from_lines([line])
    }
}

/// Text that is a source of its own.
impl From<&str> for SourceText {
    fn from(text: &str) -> Self {
        Line { text, start: 0 }.into()
    }
}

/// Collects shown text and its runs.
#[derive(Debug, Default)]
pub(super) struct Builder {
    pub(super) text: String,
    runs: Vec<Run>,
}

impl Builder {
    /// Adds text that stands at `source`.
    pub(super) fn copy(&mut self, text: &str, source: usize) {
        let shown = self.text.len();
        let goes_on = |run: &Run| run.source + (shown - run.shown) == source;
        if !self.runs.last().is_some_and(goes_on) {
            self.runs.pop_if(|run| run.shown == shown);
            self.runs.push(Run { shown, source });
        }
        self.text.push_str(text);
    }

    /// Adds a part of `from`, whose runs lead on to the original source.
    pub(super) fn copy_from(&mut self, from: &SourceText, range: Range<usize>) {
        let after = from.runs.partition_point(|run| run.shown <= range.start);
        for ix in after.saturating_sub(1)..from.runs.len() {
            let run = from.runs[ix];
            let run_end = from.runs.get(ix + 1).map_or(from.len(), |next| next.shown);
            let (start, end) = (run.shown.max(range.start), run_end.min(range.end));
            if start < end {
                self.copy(&from[start..end], run.source + (start - run.shown));
            }
            if run_end >= range.end {
                break;
            }
        }
    }

    pub(super) fn finish(self) -> SourceText {
        SourceText {
            text: self.text.into(),
            runs: self.runs,
        }
    }
}
